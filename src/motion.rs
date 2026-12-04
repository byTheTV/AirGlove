use crate::{
    finger_calibration::{FingerFlex, PinchPose},
    palm::{self, SensorMount},
    protocol::{ALL, CALIBRATING, CHANNELS, Frame, Sample},
};
use glam::{DMat3, DQuat, DVec2, DVec3 as V, Quat, Vec2};
use serde::{Deserialize, Serialize};

pub const GRAVITY: f64 = 9.80665;
pub const SPREAD: [f64; 5] = [-40., -8., 0., 8., 15.];

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum Calibration {
    #[default]
    Idle,
    Collecting,
    Ready,
    Partial,
    Failed,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Action {
    pub dx: f64,
    pub dy: f64,
    pub wheel: i32,
    pub click: Option<bool>,
    pub swipe: Option<Swipe>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Swipe {
    Up,
    Down,
    Left,
    Right,
}

impl Swipe {
    fn axis(self) -> DVec2 {
        match self {
            Self::Up => DVec2::Y,
            Self::Down => -DVec2::Y,
            Self::Left => -DVec2::X,
            Self::Right => DVec2::X,
        }
    }

    fn from_direction(direction: DVec2) -> Self {
        if direction.x.abs() >= direction.y.abs() {
            if direction.x > 0. {
                Self::Right
            } else {
                Self::Left
            }
        } else if direction.y > 0. {
            Self::Up
        } else {
            Self::Down
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum TwoFingerMode {
    #[default]
    Scroll,
    Video,
    Game,
}

fn vector(values: [i16; 3]) -> V {
    V::from_array(values.map(f64::from))
}
fn transform(rows: [V; 3], value: V) -> V {
    DMat3::from_cols(rows[0], rows[1], rows[2]).transpose() * value
}

fn screen_right(aim: V, wrist_right: V) -> V {
    let level_right = aim.cross(V::Z);
    let level_axis = level_right.normalize_or_zero();
    let toward_wrist = ((level_axis.dot(wrist_right) + 0.15) / 0.45).clamp(0., 1.);
    let weight = ((level_right.length() - 0.27) / 0.32).clamp(0., 1.) * toward_wrist;
    wrist_right
        .lerp(level_axis, weight)
        .try_normalize()
        .unwrap_or(wrist_right)
}

fn pointing_rate(aim: V, wrist_right: V, gyro: V) -> DVec2 {
    let right = screen_right(aim, wrist_right);
    let tangent = gyro.cross(aim);
    DVec2::new(tangent.dot(right), -tangent.dot(right.cross(aim)))
}

fn hand_right(hinges: [Option<V>; 3], fallback: V) -> V {
    let rights = hinges.map(|hinge| {
        let hinge = hinge?;
        let horizontal = V::new(-hinge.x, -hinge.y, 0.);
        (horizontal.length_squared() > 0.45).then(|| horizontal.normalize())
    });
    for (i, a) in rights.iter().enumerate() {
        if let Some(a) = a {
            let mut agreeing = 1;
            let mut sum = *a;
            for b in rights[i + 1..].iter().flatten() {
                if a.dot(*b) > 0.78 {
                    sum += *b;
                    agreeing += 1;
                }
            }
            if agreeing >= 2 {
                return sum.normalize();
            }
        }
    }
    fallback
}

#[derive(Clone, Copy)]
struct Pose {
    reference: DMat3,
    rows: [V; 3],
    bias: V,
    magnetic_field: V,
    accel_scale: f64,
    filtered_mag: Option<V>,
    previous_accel: Option<V>,
    settled: f64,
    bias_hold: Option<BiasHold>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct SavedSensor {
    reference: [f64; 9],
    magnetic_field: [f64; 3],
    accel_scale: f64,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SavedNeutral {
    sensors: [SavedSensor; CHANNELS],
    heading: [f64; 3],
    hand_axes: [f64; 9],
    finger_zero: [[f64; 4]; 5],
}

pub struct GloveCalibration {
    pub neutral: SavedNeutral,
    pub flex: [Option<FingerFlex>; 5],
    pub mounts: [Option<SensorMount>; 5],
    pub forward: Option<[f64; 3]>,
}

fn rotation_matrix_valid(matrix: DMat3) -> bool {
    (matrix.determinant() - 1.).abs() < 0.001
        && [matrix.x_axis, matrix.y_axis, matrix.z_axis]
            .into_iter()
            .all(|axis| (axis.length_squared() - 1.).abs() < 0.001)
}

impl SavedNeutral {
    pub fn valid(&self) -> bool {
        let heading = V::from_array(self.heading);
        (heading.length_squared() - 1.).abs() < 0.001
            && heading.z.abs() < 0.001
            && rotation_matrix_valid(DMat3::from_cols_array(&self.hand_axes))
            && self
                .finger_zero
                .iter()
                .all(|q| (DQuat::from_array(*q).length_squared() - 1.).abs() < 0.001)
            && self.sensors.iter().all(|sensor| {
                rotation_matrix_valid(DMat3::from_cols_array(&sensor.reference))
                    && V::from_array(sensor.magnetic_field).is_finite()
                    && (0.008..=0.013).contains(&sensor.accel_scale)
            })
    }
}

#[derive(Clone, Copy)]
struct BiasHold {
    accel: V,
    mag: V,
    seconds: f64,
}

struct PoseUpdate {
    rates: (V, V),
    gravity_trust: f64,
    yaw_adjustment: f64,
}

impl Pose {
    fn new(accel: V, gyro: V, mag: V) -> Self {
        let up = accel.normalize();
        let fallback = if up.x.abs() < 0.9 { V::X } else { V::Y };
        let east = up
            .cross(mag)
            .try_normalize()
            .unwrap_or_else(|| up.cross(fallback).normalize());
        let rows = [east.cross(up), east, up];
        Self {
            reference: DMat3::from_cols(rows[0], rows[1], rows[2]),
            rows,
            bias: gyro,
            magnetic_field: transform(rows, mag),
            accel_scale: if accel.length() > 100. {
                GRAVITY / accel.length()
            } else {
                0.01
            },
            filtered_mag: None,
            previous_accel: None,
            settled: 0.,
            bias_hold: None,
        }
    }

    fn direction(self, neutral: V) -> V {
        transform(self.rows, self.reference * neutral)
    }

    fn restored(mut self, saved: SavedSensor, measured_field: V) -> Option<Self> {
        let reference = DMat3::from_cols_array(&saved.reference);
        let expected = V::from_array(saved.magnetic_field);
        let up = self.reference.z_axis;
        // Prefer the saved neutral heading during a near-neutral start. A changed
        // magnetic field at the desk should not rotate five fingers independently.
        let heading = if up.dot(reference.z_axis) >= 13_f64.to_radians().cos() {
            DQuat::from_rotation_arc(reference.z_axis, up) * reference.x_axis
        } else {
            let strength = expected.length();
            if strength < 1.
                || (measured_field.length() - strength).abs() > strength * 0.18
                || (measured_field.dot(up) - expected.z).abs() > strength * 0.15
                || expected.truncate().length() < strength * 0.30
            {
                return None;
            }
            let north = up.cross(measured_field).try_normalize()?.cross(up);
            DQuat::from_axis_angle(up, -expected.y.atan2(expected.x)) * north
        };
        let east = up.cross(heading).try_normalize()?;
        self.rows = [east.cross(up), east, up];
        self.reference = reference;
        self.magnetic_field = expected;
        self.accel_scale = saved.accel_scale;
        Some(self)
    }

    fn rotation(self) -> DQuat {
        let current = DMat3::from_cols(self.rows[0], self.rows[1], self.rows[2]);
        DQuat::from_mat3(&(current.transpose() * self.reference)).normalize()
    }

    fn align_reference(&mut self, wrist: Self, mount: SensorMount, mag: V) {
        let up = self.reference.z_axis;
        let heading = mount.rotation().conjugate() * wrist.reference.x_axis;
        if let Some(east) = up.cross(heading).try_normalize() {
            self.rows = [east.cross(up), east, up];
            self.reference = DMat3::from_cols(self.rows[0], self.rows[1], self.rows[2]);
            self.magnetic_field = transform(self.rows, mag);
        }
    }

    fn gravity(self) -> V {
        let weight = ((self.settled - 0.3) / 0.4).clamp(0., 1.);
        self.previous_accel
            .and_then(V::try_normalize)
            .map_or(self.rows[2], |measured| {
                self.rows[2].lerp(measured, weight).normalize()
            })
    }

    fn update(
        &mut self,
        sample: Sample,
        dt: f64,
        wrist_trust: f64,
        shared_yaw: Option<f64>,
    ) -> PoseUpdate {
        let raw_gyro = vector(sample.gyro);
        let gyro = (raw_gyro - self.bias) * (1f64.to_radians() / 16.);
        let speed = gyro.length();
        let [mut heading, _, mut up] = self.rows;
        let accel = vector(sample.accel) * self.accel_scale;
        let mag = vector(sample.mag);
        let stationary = self.update_bias(raw_gyro, speed, accel, mag, dt);
        let gyro_floor = if self.settled > 0.6 { 0.85_f64 } else { 0.3 };
        if !stationary && speed > gyro_floor.to_radians() && dt > 0. {
            let rotate = DMat3::from_axis_angle(gyro / speed, -speed * dt);
            heading = rotate * heading;
            up = rotate * up;
        }

        let norm_error = (accel.length() - GRAVITY).abs();
        let accel_change = self
            .previous_accel
            .replace(accel)
            .map_or(f64::INFINITY, |old| old.distance(accel));
        if speed < 4_f64.to_radians() && norm_error < 0.55 && accel_change < 0.22 {
            self.settled = (self.settled + dt).min(1.);
        } else {
            self.settled = 0.;
        }
        // A sideways acceleration can have almost the same norm as gravity. Compare
        // the full vector with the gyro prediction, with a slow recovery at rest.
        let accel_error = accel.distance(GRAVITY * up);
        let immediate = ((1.65 - accel_error) / 1.15).clamp(0., 1.);
        let rest = ((self.settled - 0.42) / 0.45).clamp(0., 1.) * 0.65;
        let trust = immediate.max(rest) * wrist_trust;
        if trust > 0.
            && let Some(measured) = accel.try_normalize()
        {
            let correction = DQuat::IDENTITY.slerp(
                DQuat::from_rotation_arc(up, measured),
                trust * -(-dt / 0.36).exp_m1(),
            );
            up = (correction * up).normalize();
            heading = correction * heading;
        }
        if self.settled > 0.6
            && wrist_trust > 0.65
            && speed < 1.0f64.to_radians()
            && accel_error < 0.5
        {
            self.bias = self.bias.lerp(raw_gyro, -(-dt / 12.).exp_m1());
        }
        let east = up.cross(heading).normalize();
        heading = east.cross(up);
        // Correct slow yaw drift only while the local field resembles the neutral reading.
        let yaw_adjustment = shared_yaw.unwrap_or_else(|| {
            let strength = self.magnetic_field.length();
            if strength == 0.
                || (mag.length() - strength).abs() >= strength * 0.18
                || (mag.dot(up) - self.magnetic_field.z).abs() >= strength * 0.16
                || self.magnetic_field.truncate().length() <= strength * 0.25
            {
                return 0.;
            }
            let current = mag.dot(east).atan2(mag.dot(heading));
            let neutral = self.magnetic_field.y.atan2(self.magnetic_field.x);
            let error = (current - neutral + std::f64::consts::PI)
                .rem_euclid(std::f64::consts::TAU)
                - std::f64::consts::PI;
            if error.abs() < 0.6 {
                error * -(-dt / 4.).exp_m1()
            } else {
                0.
            }
        });
        if yaw_adjustment != 0. {
            heading = DMat3::from_axis_angle(up, yaw_adjustment) * heading;
        }
        let east = up.cross(heading).normalize();
        self.rows = [east.cross(up), east, up];
        let rate = if !stationary && speed >= 1.3f64.to_radians() {
            transform(self.rows, gyro)
        } else {
            V::ZERO
        };
        PoseUpdate {
            rates: (rate, transform(self.rows, accel) - V::Z * GRAVITY),
            gravity_trust: trust,
            yaw_adjustment,
        }
    }

    fn update_bias(&mut self, raw: V, speed: f64, accel: V, mag: V, dt: f64) -> bool {
        let average = self
            .filtered_mag
            .map_or(mag, |old| old.lerp(mag, -(-dt / 0.32).exp_m1()));
        self.filtered_mag = Some(average);
        let horizontal_field = average.cross(accel.normalize_or_zero()).length();
        let observable_yaw = horizontal_field >= average.length() * 0.26;
        let limit: f64 = if observable_yaw { 3.2 } else { 1.3 };
        if speed > limit.to_radians()
            || (accel.length() - GRAVITY).abs() > 0.65
            || average.length_squared() < 1.
        {
            self.bias_hold = None;
            return false;
        }
        let hold = self.bias_hold.get_or_insert(BiasHold {
            accel,
            mag: average,
            seconds: 0.,
        });
        // Compare with the start of the hold. A slow deliberate rotation can
        // look still between adjacent samples, but moves gravity or the field
        // over the whole interval.
        let horizontal_field = hold.mag.cross(hold.accel.normalize()).length();
        if accel.distance(hold.accel) > 0.24
            || average.distance(hold.mag) > (horizontal_field * 0.023).max(12.)
        {
            *hold = BiasHold {
                accel,
                mag: average,
                seconds: 0.,
            };
        }
        hold.seconds = (hold.seconds + dt).min(1.2);
        if hold.seconds < 0.9 {
            return false;
        }
        self.bias = self.bias.lerp(raw, -(-dt / 2.4).exp_m1());
        true
    }

    fn bias_settled(self) -> bool {
        self.bias_hold.is_some_and(|hold| hold.seconds >= 0.9)
    }
}

#[derive(Clone, Copy, Default)]
struct Window {
    start: u32,
    count: u32,
    first: V,
    sums: [V; 3],
}

impl Window {
    fn feed(&mut self, sample: Option<Sample>, stamp: u32) {
        let Some(sample) = sample else {
            *self = Self::default();
            return;
        };
        let accel = vector(sample.accel);
        let gyro = vector(sample.gyro);
        if accel.length() <= 850. || accel.length() >= 1100. || gyro.length() > 128. {
            *self = Self::default();
            return;
        }
        if self.count > 0 && accel.distance(self.first) > 75. {
            *self = Self::default();
        }
        if self.count == 0 {
            self.start = stamp;
            self.first = accel;
        }
        self.count += 1;
        self.sums[0] += accel;
        self.sums[1] += gyro;
        self.sums[2] += vector(sample.mag);
    }

    fn pose(self, stamp: u32) -> Option<Pose> {
        (self.count >= 4 && stamp.wrapping_sub(self.start) >= 750).then(|| {
            let [accel, gyro, mag] = self.sums.map(|sum| sum / f64::from(self.count));
            Pose::new(accel, gyro, mag)
        })
    }
}

#[derive(Default)]
struct PointerGestures {
    candidate: Option<u8>,
    since: u32,
    scroll_at: Option<u32>,
    scroll_ready: bool,
    click_sent: bool,
    click_blocked: bool,
    velocity: DVec2,
    video: VideoSwipe,
}

#[derive(Default)]
struct DeskPointer {
    paused: bool,
    level_since: Option<u32>,
    lift_speed: f64,
}

impl DeskPointer {
    fn update(&mut self, upright: f64, gyro_speed: f64, vertical_accel: f64, dt: f64, stamp: u32) {
        let dt = dt.min(0.055);
        let upward = (vertical_accel - 0.75).max(0.);
        self.lift_speed = (self.lift_speed + upward * dt) * (-dt / 0.09).exp();
        let rising = vertical_accel >= 2.2 && self.lift_speed >= 0.11;
        if upright < 24_f64.to_radians().cos() || rising {
            self.paused = true;
            self.level_since = None;
        } else if self.paused {
            // Wait for the hand to finish returning before accepting cursor deltas again.
            if upright >= 15_f64.to_radians().cos()
                && gyro_speed <= 0.22
                && vertical_accel.abs() <= 1.1
            {
                let since = *self.level_since.get_or_insert(stamp);
                if stamp.wrapping_sub(since) >= 95 {
                    *self = Self::default();
                }
            } else {
                self.level_since = None;
            }
        }
    }
}

#[derive(Default)]
struct GameSwipe {
    stroke: Option<GameStroke>,
    previous: Option<RecentSwipe>,
}

struct GameStroke {
    start: u32,
    turn: DVec2,
    velocity: DVec2,
}

struct RecentSwipe {
    action: Swipe,
    stamp: u32,
    quiet_since: Option<u32>,
    released: bool,
    rested: bool,
    returning: bool,
    braking: bool,
    translation_led: bool,
}

impl RecentSwipe {
    fn track_return(&mut self, turn_rate: DVec2, acceleration: DVec2, stamp: u32) {
        let axis = self.action.axis();
        let turn = turn_rate.dot(axis);
        self.returning |= turn < -0.75;
        if (turn >= 0.60 || self.translation_led && !self.released)
            && acceleration.dot(axis) <= -2.0
        {
            self.braking = true;
        }
        if turn_rate.length() <= 0.68 && acceleration.length() <= 2.25 {
            let quiet = *self.quiet_since.get_or_insert(stamp);
            if stamp.wrapping_sub(quiet) >= 45 {
                self.released = true;
                self.braking = false;
            }
            self.rested |= stamp.wrapping_sub(quiet) >= 105;
        } else {
            self.quiet_since = None;
        }
    }

    fn allows(
        &self,
        action: Swipe,
        turn_rate: DVec2,
        velocity: DVec2,
        dominance: f64,
        stamp: u32,
    ) -> bool {
        let age = stamp.wrapping_sub(self.stamp);
        let axis = action.axis();
        let turn = turn_rate.dot(axis);
        let impulse = velocity.dot(axis);
        match axis.dot(self.action.axis()) {
            0. => {
                age >= 85
                    && (self.released || dominance >= 0.45 && (turn >= 1.15 || impulse >= 0.12))
            }
            1. => age >= 125 && (self.released || self.returning),
            // A wrist naturally swings back after a flick. A second impulse
            // or a distinct pause marks a deliberate reversal.
            _ => age >= 145 && (self.rested || !self.braking && (impulse >= 0.13 || turn >= 3.0)),
        }
    }
}

impl GameSwipe {
    fn feed(
        &mut self,
        turn_rate: DVec2,
        acceleration: DVec2,
        dt: f64,
        stamp: u32,
    ) -> Option<Swipe> {
        let moving = turn_rate.length() >= 0.85 || acceleration.length() >= 2.35;
        if let Some(previous) = &mut self.previous {
            let was_released = previous.released;
            previous.track_return(turn_rate, acceleration, stamp);
            if !was_released && previous.released {
                self.stroke = None;
            }
        }
        if self.stroke.is_none() && !moving {
            return None;
        }
        let stroke = self.stroke.get_or_insert(GameStroke {
            start: stamp,
            turn: DVec2::ZERO,
            velocity: DVec2::ZERO,
        });
        let dt = dt.min(0.055);
        stroke.turn = (stroke.turn + turn_rate * dt) * (-dt / 0.16).exp();
        let impulse = acceleration.normalize_or_zero() * (acceleration.length() - 0.65).max(0.);
        stroke.velocity = (stroke.velocity + impulse * dt) * (-dt / 0.11).exp();
        let elapsed = stamp.wrapping_sub(stroke.start);
        let turn = stroke.turn / 6.2_f64.to_radians();
        let translation = stroke.velocity / 0.22;
        let turn_score = turn.abs().max_element();
        let angular_leads = turn_score >= 0.65 && turn.dot(translation) >= -0.5;
        let direction = if angular_leads { turn } else { translation };
        let strength = direction.abs().max_element();
        let dominance = strength - direction.abs().min_element();
        let vertical = direction.y.abs() > direction.x.abs();
        let vertical_sign = direction.y.signum();
        // Lifting often starts with a slow downward wind-up. Require an actual
        // downward impulse or a fast wrist rotation to emit a roll.
        let vertical_committed = !vertical
            || turn_rate.y * vertical_sign >= if vertical_sign > 0. { 1.10 } else { 1.9 }
            || stroke.velocity.y * vertical_sign >= 0.20;
        let decisive = strength >= 1.22 && dominance >= 0.45;
        let min_stroke = if decisive { 25 } else { 50 };
        if elapsed < min_stroke
            || strength < 1.
            || !vertical_committed
            || dominance < 0.25 && elapsed < 120
        {
            if elapsed >= 190 || elapsed >= 90 && !moving && strength < 0.65 {
                self.stroke = None;
            }
            return None;
        }
        let action = Swipe::from_direction(direction);
        let velocity = stroke.velocity;
        self.stroke = None;
        if self
            .previous
            .as_ref()
            .is_some_and(|previous| !previous.allows(action, turn_rate, velocity, dominance, stamp))
        {
            return None;
        }
        self.previous = Some(RecentSwipe {
            action,
            stamp,
            quiet_since: None,
            released: false,
            rested: false,
            returning: false,
            braking: false,
            translation_led: !angular_leads,
        });
        Some(action)
    }

    fn pause(&mut self) {
        self.stroke = None;
    }
}

fn game_grip(fingers: u8) -> bool {
    // Keep the pointing and hoverboard poses available. No particular grip is needed to run.
    !matches!(fingers, 4 | 10)
}

#[derive(Default)]
struct GameClick {
    thumb_at_open: Option<f64>,
    pressed_since: Option<u32>,
    pose_open: bool,
}

impl GameClick {
    fn feed_pose(&mut self, closed: Option<bool>, stamp: u32) -> bool {
        match closed {
            Some(false) => {
                self.pose_open = true;
                self.pressed_since = None;
                false
            }
            Some(true) if self.pose_open => {
                if stamp.wrapping_sub(*self.pressed_since.get_or_insert(stamp)) < 45 {
                    return false;
                }
                *self = Self::default();
                true
            }
            _ => {
                self.pressed_since = None;
                false
            }
        }
    }

    fn feed(&mut self, thumb: f64, index: f64, index_open: bool, stamp: u32) -> bool {
        if index_open {
            let baseline = self.thumb_at_open.get_or_insert(thumb);
            *baseline = baseline.min(thumb);
            self.pressed_since = None;
            return false;
        }
        let Some(baseline) = self.thumb_at_open else {
            return false;
        };
        if index < 0.43 || thumb < 0.28 || thumb - baseline < 0.10 {
            self.pressed_since = None;
            return false;
        }
        if stamp.wrapping_sub(*self.pressed_since.get_or_insert(stamp)) < 45 {
            return false;
        }
        *self = Self::default();
        true
    }
}

#[derive(Default)]
struct VideoSwipe {
    origin: Option<f64>,
    speed: f64,
    travel: f64,
    fired: Option<u32>,
}

impl VideoSwipe {
    fn feed(&mut self, pitch: f64, vertical: f64, dt: f64, now: u32) -> i32 {
        let origin = *self.origin.get_or_insert(pitch);
        let tilt = pitch - origin;
        if let Some(sent) = self.fired {
            if now.wrapping_sub(sent) >= 300
                && tilt.abs() < 4_f64.to_radians()
                && vertical.abs() < 0.9
            {
                self.fired = None;
            }
            return 0;
        }
        let dt = dt.min(0.06);
        let acceleration = vertical.signum() * (vertical.abs() - 0.4).max(0.);
        self.speed = (self.speed + acceleration * dt) * (-dt / 0.16).exp();
        self.travel = (self.travel + self.speed * dt) * (-dt / 0.28).exp();
        let direction = if tilt.abs() >= 10_f64.to_radians() {
            tilt.signum()
        } else if self.travel.abs() >= 0.022 && self.speed.abs() >= 0.095 {
            self.travel.signum()
        } else {
            return 0;
        };
        self.speed = 0.;
        self.travel = 0.;
        self.fired = Some(now);
        direction as i32
    }
}

#[derive(Clone, Copy)]
pub struct HandPose {
    pub rotation: Quat,
    pub palm_rotation: Quat,
    // Distal pitch and sideways spread relative to each finger's neutral pose.
    pub fingers: [Vec2; 5],
    pub pinch: f32,
}

impl Default for HandPose {
    fn default() -> Self {
        Self {
            rotation: Quat::IDENTITY,
            palm_rotation: Quat::IDENTITY,
            fingers: [Vec2::ZERO; 5],
            pinch: 0.,
        }
    }
}

pub type Rates = [(V, V); CHANNELS];
pub struct MountCalibration {
    pub mounts: [Option<SensorMount>; 5],
    pub flex: [Option<FingerFlex>; 5],
    pub forward: [f64; 3],
}

pub struct Motion {
    poses: [Option<Pose>; CHANNELS],
    pub finger_flex: [Option<FingerFlex>; 5],
    pub pinch_pose: Option<PinchPose>,
    pub sensor_mounts: [Option<SensorMount>; 5],
    pub measured_forward: Option<[f64; 3]>,
    finger_zero: [DQuat; 5],
    finger_drift: [f64; 5],
    palm_offset: DQuat,
    pub calibrating_finger: Option<usize>,
    last_sample: [Option<u32>; CHANNELS],
    pub directions: [Option<V>; CHANNELS],
    pub extended: [Option<bool>; 5],
    forward: V,
    right: V,
    hand_axes: DMat3,
    last_stamp: Option<u32>,
    valid: u8,
    windows: [Window; CHANNELS],
    mount_windows: [Window; CHANNELS],
    calibration_start: Option<u32>,
    pending_neutral: Option<SavedNeutral>,
    two_finger_mode: TwoFingerMode,
    pub calibration: Calibration,
    pub rates: Option<Rates>,
    pointer: PointerGestures,
    desk_pointer: DeskPointer,
    game_swipe: GameSwipe,
    game_click: GameClick,
}

impl Default for Motion {
    fn default() -> Self {
        Self {
            poses: [None; CHANNELS],
            finger_flex: [None; 5],
            pinch_pose: None,
            sensor_mounts: [None; 5],
            measured_forward: None,
            finger_zero: [DQuat::IDENTITY; 5],
            finger_drift: [0.; 5],
            palm_offset: DQuat::IDENTITY,
            calibrating_finger: None,
            last_sample: [None; CHANNELS],
            directions: [None; CHANNELS],
            extended: [None; 5],
            forward: V::Y,
            right: V::X,
            hand_axes: DMat3::IDENTITY,
            last_stamp: None,
            valid: 0,
            windows: [Window::default(); CHANNELS],
            mount_windows: [Window::default(); CHANNELS],
            calibration_start: None,
            pending_neutral: None,
            two_finger_mode: TwoFingerMode::default(),
            calibration: Calibration::Idle,
            rates: None,
            pointer: PointerGestures::default(),
            desk_pointer: DeskPointer::default(),
            game_swipe: GameSwipe::default(),
            game_click: GameClick::default(),
        }
    }
}

impl Motion {
    pub fn calibration_settings(&self) -> Option<GloveCalibration> {
        Some(GloveCalibration {
            neutral: self.neutral_settings()?,
            flex: self.finger_flex,
            mounts: self.sensor_mounts,
            forward: self.measured_forward,
        })
    }

    pub fn restore_neutral(&mut self, saved: SavedNeutral) {
        if saved.valid() {
            self.calibrate();
            self.pending_neutral = Some(saved);
        }
    }

    pub fn restoring(&self) -> bool {
        self.pending_neutral.is_some()
    }

    pub fn neutral_settings(&self) -> Option<SavedNeutral> {
        if !self.ready() {
            return None;
        }
        let sensors = self.poses.map(|pose| {
            pose.map(|pose| SavedSensor {
                reference: pose.reference.to_cols_array(),
                magnetic_field: pose.magnetic_field.to_array(),
                accel_scale: pose.accel_scale,
            })
        });
        if sensors.iter().any(Option::is_none) {
            return None;
        }
        Some(SavedNeutral {
            sensors: sensors.map(Option::unwrap),
            heading: self.forward.to_array(),
            hand_axes: self.hand_axes.to_cols_array(),
            finger_zero: self.finger_zero.map(|axis| axis.to_array()),
        })
    }
    pub fn calibrate(&mut self) {
        *self = Self {
            calibration: Calibration::Collecting,
            finger_flex: self.finger_flex,
            sensor_mounts: self.sensor_mounts,
            measured_forward: self.measured_forward,
            ..Self::default()
        };
    }

    pub fn ready(&self) -> bool {
        self.calibration == Calibration::Ready && self.valid == ALL
    }

    pub fn palm_up(&self) -> Option<V> {
        self.palm_direction(V::Z)
    }

    fn palm_direction(&self, direction: V) -> Option<V> {
        let wrist = self.poses[0]?;
        Some(wrist.direction(
            wrist.reference.transpose() * (self.palm_offset * (wrist.reference * direction)),
        ))
    }

    fn relative_finger(&self, index: usize) -> Option<DQuat> {
        self.directions[0]?;
        self.directions[index + 1]?;
        let wrist = self.poses[0]?;
        let finger = self.poses[index + 1]?;
        let wrist_axes = DQuat::from_mat3(&wrist.reference).normalize();
        Some(wrist_axes * wrist.rotation().conjugate() * finger.rotation() * wrist_axes.conjugate())
    }

    pub fn finger_calibration_pose(&self, index: usize) -> Option<DQuat> {
        Some(self.palm_offset.conjugate() * self.relative_finger(index)?)
    }

    pub fn pinch_sample(&self) -> Option<[DQuat; 2]> {
        if !self.ready() {
            return None;
        }
        // Compare sensor attitudes in wrist coordinates, including sideways
        // rotation of the thumb. A turn of the whole wrist cancels out.
        let body = |i: usize| {
            let [x, y, z] = self.poses[i]?.rows;
            Some(DMat3::from_cols(x, y, z))
        };
        let wrist = body(0)?;
        Some([
            DQuat::from_mat3(&(wrist * body(1)?.transpose())).normalize(),
            DQuat::from_mat3(&(wrist * body(2)?.transpose())).normalize(),
        ])
    }

    pub fn pinch_closure(&self) -> f32 {
        if let Some(pose) = self.pinch_pose
            && let Some(sample) = self.pinch_sample()
        {
            return pose.closure(sample) as f32;
        }
        0.
    }

    pub fn reset_mount_capture(&mut self) {
        self.mount_windows = [Window::default(); CHANNELS];
    }

    pub fn capture_mounts(&mut self, frame: Frame) -> Option<MountCalibration> {
        for (window, sample) in self.mount_windows.iter_mut().zip(frame.samples) {
            window.feed(sample, frame.millis);
        }
        let observed = self.mount_windows.map(|window| window.pose(frame.millis));
        let wrist_rest = self.poses[0]?.reference;
        let wrist_tilted = observed[0]?.reference.z_axis;
        let wrist_angle = wrist_rest.z_axis.angle_between(wrist_tilted);
        if !(28_f64.to_radians()..=100_f64.to_radians()).contains(&wrist_angle) {
            return None;
        }
        let mut mounts = [None; 5];
        let mut flex = self.finger_flex;
        for i in 0..5 {
            let rest = self.poses[i + 1]?.reference;
            let tilted = observed[i + 1]?.reference.z_axis;
            if (rest.z_axis.angle_between(tilted) - wrist_angle).abs() > 19_f64.to_radians() {
                return None;
            }
            let mount = SensorMount::from_gravity(
                [wrist_rest.z_axis, wrist_tilted],
                [rest.z_axis, tilted],
            )?;
            let old = DQuat::from_mat3(&(wrist_rest * rest.transpose())).normalize();
            flex[i] = flex[i].map(|setting| setting.reorient(mount.rotation() * old.conjugate()));
            mounts[i] = Some(mount);
        }
        let forward = (wrist_tilted - wrist_rest.z_axis * wrist_tilted.dot(wrist_rest.z_axis))
            .try_normalize()?
            .to_array();
        Some(MountCalibration {
            mounts,
            flex,
            forward,
        })
    }

    pub fn apply_mounts(&mut self, calibrated: MountCalibration) {
        *self = Self {
            sensor_mounts: calibrated.mounts,
            finger_flex: calibrated.flex,
            measured_forward: Some(calibrated.forward),
            ..Self::default()
        };
    }

    fn update_palm(&mut self, dt: f64) {
        let gravity_fit = self.poses[0].and_then(|wrist| {
            let pairs = std::array::from_fn(|i| {
                if self.calibrating_finger == Some(i) {
                    return None;
                }
                let corrected = self.finger_zero[i] * self.mounted_gravity(i)?;
                Some((self.finger_flex[i]?.axis(), corrected))
            });
            palm::fit_gravity(pairs, wrist.gravity())
        });
        let axes = std::array::from_fn(|i| {
            if self.calibrating_finger == Some(i) {
                return None;
            }
            let axis = self.finger_flex[i]?.axis();
            let delta = self.relative_finger(i)? * self.finger_zero[i].conjugate();
            Some((axis, delta * axis))
        });
        let (target, tau) = gravity_fit
            .or_else(|| {
                self.sensor_mounts
                    .iter()
                    .all(Option::is_none)
                    .then(|| palm::fit(axes, self.palm_offset))
                    .flatten()
            })
            .map_or((DQuat::IDENTITY, 0.20), |fit| (fit, 0.055));
        self.palm_offset = self.palm_offset.slerp(target, -(-dt / tau).exp_m1());
    }

    pub fn set_finger_flex(&mut self, index: usize, flex: Option<FingerFlex>, zero: DQuat) {
        self.finger_flex[index] = flex;
        self.finger_zero[index] = zero;
        self.finger_drift[index] = 0.;
        self.pointer = PointerGestures::default();
        self.extended[index] = None;
    }

    fn measured_flex(&self, index: usize) -> Option<(f64, DQuat)> {
        let delta = self.finger_calibration_pose(index)? * self.finger_zero[index].conjugate();
        let (bend, swing) = self.finger_flex[index]?.measure(delta);
        Some(((bend + self.finger_drift[index]).clamp(-0.3, 1.12), swing))
    }

    fn correct_finger_drift(&mut self, index: usize, dt: f64) -> Option<()> {
        let wrist = self.poses[0]?;
        if !wrist.bias_settled()
            || !self.poses[index + 1]?.bias_settled()
            || self.calibrating_finger == Some(index)
        {
            return None;
        }
        let setting = self.finger_flex[index]?;
        let local_up = self.palm_offset.conjugate() * wrist.gravity();
        let finger_up = self.finger_zero[index] * self.mounted_gravity(index)?;
        let (angle, trust) = palm::gravity_bend(setting.axis(), local_up, finger_up)?;
        if trust < 0.75 {
            return None;
        }
        let delta = self.finger_calibration_pose(index)? * self.finger_zero[index].conjugate();
        let (bend, swing) = setting.measure(delta);
        if swing.w.abs() < 0.92 {
            return None;
        }
        let anchored = setting
            .measure(DQuat::from_axis_angle(setting.axis(), angle))
            .0;
        let target = (anchored - bend).clamp(-0.42, 0.42);
        let drift = &mut self.finger_drift[index];
        *drift += (target - *drift) * -(-dt / 7.).exp_m1();
        Some(())
    }

    fn mounted_gravity(&self, index: usize) -> Option<V> {
        self.directions[index + 1]?;
        Some(self.sensor_mounts[index]?.rotation() * self.poses[index + 1]?.gravity())
    }

    pub fn gesture_finger_angle(&self, index: usize, up: V) -> f64 {
        self.measured_flex(index).map_or_else(
            || {
                self.directions[index + 1].map_or(0., |direction| {
                    (-direction.dot(up)).clamp(-1., 1.).asin().to_degrees()
                })
            },
            |(flex, _)| flex * 75.,
        )
    }

    pub fn hand_pose(&self) -> Option<(Quat, Quat, [Option<Vec2>; 5])> {
        let wrist = self.poses[0]?;
        self.directions[0]?;
        let axes = self.hand_axes;
        let world_from_wrist = DMat3::from_cols(
            wrist.direction(axes.x_axis),
            wrist.direction(axes.y_axis),
            wrist.direction(axes.z_axis),
        );
        let rotation = DQuat::from_mat3(&(axes.transpose() * world_from_wrist))
            .normalize()
            .as_quat();
        let reference = wrist.reference * axes;
        let palm_rotation = DQuat::from_mat3(
            &(reference.transpose() * DMat3::from_quat(self.palm_offset) * reference),
        )
        .normalize()
        .as_quat();
        let world_from_hand = world_from_wrist * DMat3::from_quat(palm_rotation.as_dquat());
        let fingers = std::array::from_fn(|i| {
            let (s, c) = SPREAD[i].to_radians().sin_cos();
            if let Some((flex, swing)) = self.measured_flex(i) {
                let neutral = axes.x_axis * s + axes.y_axis * c;
                let side = axes.x_axis * c - axes.y_axis * s;
                let local = wrist.reference * neutral;
                let sideways = (swing * local).dot(wrist.reference * side);
                let degrees: f64 = if i == 0 { 103. } else { 124. };
                return Some(Vec2::new(
                    (flex * degrees.to_radians()).clamp(-0.38, 2.45) as f32,
                    sideways.clamp(-0.36, 0.36).asin() as f32,
                ));
            }
            let local = world_from_hand.transpose() * self.directions[i + 1]?;
            let along = local.x * s + local.y * c;
            let side = local.x * c - local.y * s;
            let pitch = (-local.z).atan2(along);
            // Around a closed fist +/- PI are the same orientation.
            let pitch = if pitch < -2.35 {
                std::f64::consts::PI
            } else {
                pitch
            };
            Some(Vec2::new(
                pitch.clamp(-0.4, 3.1) as f32,
                side.clamp(-0.6, 0.6).asin() as f32,
            ))
        });
        Some((rotation, palm_rotation, fingers))
    }

    pub fn align_heading(&mut self) -> bool {
        let Some(palm) = self.poses[0] else {
            return false;
        };
        let mut direction = palm.reference.transpose() * palm.rows[2];
        direction.z = 0.;
        if direction.length() < 0.25 {
            return false;
        }
        self.forward = direction.normalize();
        self.right = self.forward.cross(V::Z);
        self.pointer = PointerGestures::default();
        true
    }

    fn collect(&mut self, frame: Frame) {
        if frame.flags & CALIBRATING != 0 {
            self.calibrate();
            return;
        }
        let start = *self.calibration_start.get_or_insert(frame.millis);
        for (window, sample) in self.windows.iter_mut().zip(frame.samples) {
            window.feed(sample, frame.millis);
        }
        if frame.millis.wrapping_sub(start) < 1250 {
            return;
        }
        let poses = self.windows.map(|window| window.pose(frame.millis));
        if let Some(saved) = &self.pending_neutral {
            let restored: [Option<Pose>; CHANNELS] = std::array::from_fn(|i| {
                let window = self.windows[i];
                poses[i]?.restored(saved.sensors[i], window.sums[2] / f64::from(window.count))
            });
            if restored.iter().all(Option::is_some) {
                self.poses = restored;
                self.forward = V::from_array(saved.heading);
                self.right = self.forward.cross(V::Z);
                self.hand_axes = DMat3::from_cols_array(&saved.hand_axes);
                self.finger_zero = saved.finger_zero.map(DQuat::from_array);
                self.pending_neutral = None;
                self.calibration = Calibration::Ready;
                // This sample is already included in the observed startup pose.
                self.last_stamp = Some(frame.millis);
            }
            return;
        }
        if poses.iter().any(Option::is_none) && frame.millis.wrapping_sub(start) < 5000 {
            return;
        }
        self.poses = poses;
        let Some(palm) = self.poses[0] else {
            self.calibration = Calibration::Failed;
            return;
        };
        for (i, mount) in self.sensor_mounts.into_iter().enumerate() {
            if let (Some(pose), Some(mount)) = (&mut self.poses[i + 1], mount) {
                let legacy_reference = pose.reference;
                let window = self.windows[i + 1];
                pose.align_reference(palm, mount, window.sums[2] / f64::from(window.count));
                if let Some(flex) = self.finger_flex[i]
                    && !flex.aligned()
                {
                    // Convert the learned axis through its original local sensor frame.
                    let old_to_shared = palm.reference
                        * pose.reference.transpose()
                        * legacy_reference
                        * palm.reference.transpose();
                    self.finger_flex[i] =
                        Some(flex.reorient(DQuat::from_mat3(&old_to_shared).normalize()));
                }
            }
        }
        let local_forward = self.measured_forward.map_or(V::Y, V::from_array);
        let mut forward = palm.reference.transpose() * local_forward;
        let horizontal = forward.z.abs() < 0.9;
        forward.z = 0.;
        self.forward = if horizontal {
            forward.try_normalize().unwrap_or(V::Y)
        } else {
            V::Y
        };
        self.right = self.forward.cross(V::Z);
        // The small board can be mounted sideways. The main finger hinges give
        // a better indication of the hand's anatomical lateral direction.
        let hinges = [1, 2, 3].map(|i| {
            self.sensor_mounts[i]?;
            Some(palm.reference.transpose() * self.finger_flex[i]?.axis())
        });
        let lateral = if self.measured_forward.is_some() {
            self.right
        } else {
            hand_right(hinges, self.right)
        };
        self.hand_axes = DMat3::from_cols(lateral, V::Z.cross(lateral), V::Z);
        self.calibration = if self.poses.iter().all(Option::is_some) {
            Calibration::Ready
        } else {
            Calibration::Partial
        };
    }

    pub fn feed(&mut self, frame: Frame, sensitivity: f64) -> Action {
        self.valid = frame.valid();
        self.rates = None;
        if self.calibration == Calibration::Collecting {
            self.collect(frame);
        }
        let elapsed = self
            .last_stamp
            .replace(frame.millis)
            .map_or(0, |previous| frame.millis.wrapping_sub(previous));
        if elapsed > 350 || frame.flags & CALIBRATING != 0 {
            if matches!(self.calibration, Calibration::Ready | Calibration::Partial) {
                *self = Self {
                    finger_flex: self.finger_flex,
                    sensor_mounts: self.sensor_mounts,
                    measured_forward: self.measured_forward,
                    ..Self::default()
                };
            }
            return Action::default();
        }
        let dt = f64::from(elapsed) / 1000.;
        self.directions = [None; CHANNELS];
        let mut rates = [(V::ZERO, V::ZERO); CHANNELS];
        let mut wrist_trust = 0.;
        let mut wrist_yaw = 0.;
        for (channel, (sample, rate)) in frame.samples.into_iter().zip(&mut rates).enumerate() {
            if let (Some(mut pose), Some(sample)) = (self.poses[channel], sample) {
                self.last_sample[channel] = Some(frame.millis);
                let trust = if channel == 0 { 1. } else { wrist_trust };
                let mounted_finger = channel > 0 && self.sensor_mounts[channel - 1].is_some();
                let updated = pose.update(sample, dt, trust, mounted_finger.then_some(wrist_yaw));
                *rate = updated.rates;
                if channel == 0 {
                    // The sensors share the translation of the hand. Don't let
                    // separate gravity corrections turn that into finger flex.
                    wrist_trust = updated.gravity_trust;
                    // A correction of the shared world heading must not look like a finger turn.
                    wrist_yaw = updated.yaw_adjustment;
                }
                self.poses[channel] = Some(pose);
                let mut neutral = self.forward;
                if channel > 0 {
                    let spread = SPREAD[channel - 1].to_radians();
                    neutral =
                        self.hand_axes.y_axis * spread.cos() + self.hand_axes.x_axis * spread.sin();
                }
                self.directions[channel] = Some(pose.direction(neutral));
            } else {
                if self.poses[channel].is_some()
                    && self.last_sample[channel]
                        .is_none_or(|last| frame.millis.wrapping_sub(last) >= 350)
                {
                    self.poses[channel] = None;
                    self.calibration = Calibration::Partial;
                }
                if channel > 0 {
                    self.extended[channel - 1] = None;
                }
            }
        }
        self.update_palm(dt);
        for i in 0..5 {
            self.correct_finger_drift(i, dt);
            let straight = self.extended[i] == Some(true);
            self.extended[i] = if let Some((bend, _)) = self.measured_flex(i) {
                Some(bend < if straight { 0.37 } else { 0.22 })
            } else if let (Some(direction), Some(_)) = (self.directions[i + 1], self.directions[0])
            {
                let (s, c) = SPREAD[i].to_radians().sin_cos();
                let neutral = self.hand_axes.y_axis * c + self.hand_axes.x_axis * s;
                let angle: f64 = if straight { 42. } else { 27. };
                self.palm_direction(neutral)
                    .map(|palm| direction.dot(palm) >= angle.to_radians().cos())
            } else {
                None
            };
        }
        if !self.ready() {
            self.pointer = PointerGestures::default();
            self.game_swipe.pause();
            self.game_click = GameClick::default();
            return Action::default();
        }
        self.rates = Some(rates);
        self.gesture(frame.millis, dt, rates, sensitivity)
    }

    pub fn set_two_finger_mode(&mut self, mode: TwoFingerMode) {
        if self.two_finger_mode != mode {
            self.two_finger_mode = mode;
            self.pointer = PointerGestures::default();
            self.game_swipe = GameSwipe::default();
            self.game_click = GameClick::default();
        }
    }

    fn extended_mask(&self) -> u8 {
        self.extended
            .iter()
            .enumerate()
            .fold(0u8, |mask, (i, straight)| {
                mask | (u8::from(*straight == Some(true)) << (i + 1))
            })
    }

    pub fn game_grip_ready(&self) -> bool {
        self.ready() && game_grip(self.extended_mask()) && self.pinch_closure() < 0.62
    }

    pub fn pointer_paused(&self) -> bool {
        self.ready() && self.desk_pointer.paused
    }

    fn gesture(&mut self, stamp: u32, dt: f64, rates: Rates, sensitivity: f64) -> Action {
        let wrist_up = self.poses[0].map_or(V::Z, |pose| pose.direction(V::Z));
        let palm_up = self.palm_up().unwrap_or(wrist_up);
        self.desk_pointer.update(
            wrist_up.z.min(palm_up.z),
            rates[0].0.length(),
            rates[0].1.z,
            dt,
            stamp,
        );
        let fingers = self.extended_mask();
        let game = self.two_finger_mode == TwoFingerMode::Game;
        let pinch = if game { self.pinch_closure() } else { 0. };
        let clicking = if game && let Some(pose) = self.pinch_pose {
            let closed = self.pinch_sample().and_then(|sample| pose.position(sample));
            self.game_click.feed_pose(closed, stamp)
        } else if game && fingers & 0b111000 == 0 {
            let up = self.palm_up().unwrap_or(V::Z);
            let thumb = self.gesture_finger_angle(0, up) / 75.;
            let index = self.gesture_finger_angle(1, up) / 75.;
            self.game_click.feed(thumb, index, fingers & 4 != 0, stamp)
        } else {
            self.game_click = GameClick::default();
            false
        };
        if clicking {
            self.game_swipe.pause();
            return Action {
                click: Some(false),
                ..Action::default()
            };
        }
        if game {
            if game_grip(fingers) && pinch < 0.62 {
                let aim = self.directions[0].unwrap_or(self.forward);
                let level = aim.cross(V::Z);
                let right = if level.length() >= 0.3 {
                    level.normalize()
                } else {
                    self.poses[0].map_or(self.right, |wrist| wrist.direction(self.right))
                };
                let tangent = rates[0].0.cross(aim);
                let turn = DVec2::new(tangent.dot(right), tangent.dot(right.cross(aim)));
                let horizontal = (right - V::Z * right.z).normalize_or_zero();
                let acceleration = DVec2::new(rates[0].1.dot(horizontal), rates[0].1.z);
                return Action {
                    swipe: self.game_swipe.feed(turn, acceleration, dt, stamp),
                    ..Action::default()
                };
            }
            self.game_swipe.pause();
        }
        let state = &mut self.pointer;
        if state.candidate != Some(fingers) {
            *state = PointerGestures {
                candidate: Some(fingers),
                since: stamp,
                scroll_at: state.scroll_at,
                ..PointerGestures::default()
            };
        }
        let age = stamp.wrapping_sub(state.since);
        if self.two_finger_mode == TwoFingerMode::Video && fingers == 0b1100 {
            let aim = self.directions[0].unwrap_or(self.forward);
            let wheel = if age >= 70 {
                state
                    .video
                    .feed(aim.z.clamp(-1., 1.).asin(), rates[0].1.z, dt, stamp)
            } else {
                0
            };
            return Action {
                wheel,
                ..Action::default()
            };
        }
        let pointing = if game {
            fingers == 4
        } else {
            fingers.count_ones() == 1
        };
        if pointing {
            const ENGAGE_MS: u32 = 32;
            if age < ENGAGE_MS || self.desk_pointer.paused {
                state.velocity = DVec2::ZERO;
                return Action::default();
            }
            // The finger enables pointing. Wrist yaw and elevation steer the cursor.
            let aim = self.directions[0].unwrap_or(self.forward);
            let right = self.poses[0].map_or(self.right, |wrist| wrist.direction(self.right));
            let rate = pointing_rate(aim, right, rates[0].0);
            let speed = rate.length();
            let noise_floor = if game { 0.018 } else { 0.035 };
            let speed_above_noise = (speed - noise_floor).clamp(0., 4.);
            if speed_above_noise == 0. {
                state.velocity = DVec2::ZERO;
                return Action::default();
            }
            // Low gain for precise corrections. A faster wrist turn covers more screen.
            let gain = 240. + 1060. * speed_above_noise / (speed_above_noise + 0.75);
            let target = rate.normalize_or_zero() * (gain * speed_above_noise);
            if target.dot(state.velocity) < 0. {
                state.velocity = DVec2::ZERO;
            }
            let step = dt.min(f64::from(age - ENGAGE_MS) / 1000.);
            let tau = 0.009 + 0.018 / (1. + 3. * speed_above_noise);
            let blend = -(-step / tau).exp_m1();
            // Integrate the filter over the packet interval so gain stays stable across rates.
            let delta = (target * step + (state.velocity - target) * (tau * blend)) * sensitivity;
            state.velocity = state.velocity.lerp(target, blend);
            return Action {
                dx: delta.x.clamp(-200., 200.),
                dy: delta.y.clamp(-200., 200.),
                ..Action::default()
            };
        }
        if age >= 80 && fingers.count_ones() >= 2 {
            let vertical = rates[0].1.z;
            if vertical.abs() < 1.1 {
                state.scroll_ready = true;
            }
            if vertical.abs() >= 2.6 {
                state.click_blocked = true;
                if self.two_finger_mode == TwoFingerMode::Scroll
                    && fingers.count_ones() == 2
                    && state.scroll_ready
                    && state
                        .scroll_at
                        .is_none_or(|last| stamp.wrapping_sub(last) >= 450)
                {
                    state.scroll_ready = false;
                    state.scroll_at = Some(stamp);
                    return Action {
                        wheel: if vertical > 0. { 1 } else { -1 },
                        ..Action::default()
                    };
                }
            }
            let click_pose = fingers == 10 || !game && fingers == 6;
            if click_pose && age >= 260 && !state.click_sent && !state.click_blocked {
                state.click_sent = true;
                return Action {
                    click: Some(fingers == 10),
                    ..Action::default()
                };
            }
        }
        Action::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_swipes_select_the_dominant_direction_and_rearm_without_a_fixed_pose() {
        for (movement, expected) in [
            (DVec2::new(-2.8, 0.6), Swipe::Left),
            (DVec2::new(2.8, 0.), Swipe::Right),
            (DVec2::new(0.3, 2.8), Swipe::Up),
            (DVec2::new(0., -2.8), Swipe::Down),
        ] {
            let mut swipe = GameSwipe::default();
            let results: Vec<_> = (0..1000)
                .step_by(25)
                .filter_map(|stamp| {
                    let rate = match stamp {
                        0..=125 | 700..=825 => movement,
                        225..=375 => movement * -0.7,
                        _ => DVec2::ZERO,
                    };
                    swipe.feed(rate, DVec2::ZERO, 0.025, stamp)
                })
                .collect();
            assert_eq!(results, [expected, expected]);
        }
    }

    #[test]
    fn game_swipes_detect_translation_and_ignore_the_braking_motion() {
        for (accel, expected) in [(DVec2::Y * 5., Swipe::Up), (-DVec2::X * 5., Swipe::Left)] {
            let mut swipe = GameSwipe::default();
            let actions: Vec<_> = (0..10)
                .filter_map(|frame| {
                    let linear = if frame < 5 { accel } else { -accel };
                    swipe.feed(DVec2::ZERO, linear, 0.025, frame * 25)
                })
                .collect();
            assert_eq!(actions, [expected]);
        }
        assert!(game_grip(0b111110));
        assert!(game_grip(0b1100));
        assert!(game_grip(0));
        assert!(!game_grip(4));
        assert!(!game_grip(10));
    }

    #[test]
    fn game_swipes_accept_a_quick_sequence_on_alternating_axes() {
        let mut swipe = GameSwipe::default();
        let actions: Vec<_> = (0..425)
            .step_by(25)
            .filter_map(|stamp| {
                let rate = match stamp {
                    0..=50 => DVec2::Y * 4.0,
                    75..=175 => DVec2::X * 4.0,
                    200..=275 => -DVec2::Y * 4.0,
                    300..=400 => -DVec2::X * 4.0,
                    _ => DVec2::ZERO,
                };
                swipe
                    .feed(rate, DVec2::ZERO, 0.025, stamp)
                    .map(|action| (stamp, action))
            })
            .collect();
        assert_eq!(
            actions
                .iter()
                .map(|(_, action)| *action)
                .collect::<Vec<_>>(),
            [Swipe::Up, Swipe::Right, Swipe::Down, Swipe::Left]
        );
        assert!(actions.windows(2).all(|pair| pair[1].0 - pair[0].0 <= 150));
    }

    #[test]
    fn quick_deliberate_reverse_works_but_braking_then_returning_does_not_repeat() {
        for axis in [DVec2::X, DVec2::Y] {
            let forward = Swipe::from_direction(axis);
            let reverse = Swipe::from_direction(-axis);
            let mut swipe = GameSwipe::default();
            let actions: Vec<_> = (0..300)
                .step_by(25)
                .filter_map(|stamp| {
                    let (turn, accel) = match stamp {
                        0..=75 => (4., 1.),
                        150..=275 => (-3.4, -4.),
                        _ => (0., 0.),
                    };
                    swipe
                        .feed(axis * turn, axis * accel, 0.025, stamp)
                        .map(|action| (stamp, action))
                })
                .collect();
            assert_eq!(actions.len(), 2);
            assert_eq!((actions[0].1, actions[1].1), (forward, reverse));
            assert!(actions[1].0 - actions[0].0 <= 225);

            let mut swipe = GameSwipe::default();
            let actions: Vec<_> = (0..475)
                .step_by(25)
                .filter_map(|stamp| {
                    let (turn, accel) = match stamp {
                        0..=75 => (3.6, 2.6),
                        100..=175 => (2., -4.),
                        200..=300 => (-2., -3.7),
                        325..=400 => (-1.7, 0.),
                        _ => (0., 0.),
                    };
                    swipe.feed(axis * turn, axis * accel, 0.025, stamp)
                })
                .collect();
            assert_eq!(actions, [forward]);
        }
    }

    #[test]
    fn downward_windup_does_not_consume_a_jump() {
        let mut swipe = GameSwipe::default();
        let actions: Vec<_> = (0..400)
            .step_by(25)
            .filter_map(|stamp| {
                let (turn, accel) = match stamp {
                    0..=150 => (-0.9, 0.),
                    175..=300 => (2.7, 3.2),
                    _ => (0., 0.),
                };
                swipe.feed(DVec2::Y * turn, DVec2::Y * accel, 0.025, stamp)
            })
            .collect();
        assert_eq!(actions, [Swipe::Up]);
    }

    #[test]
    fn game_click_needs_a_full_pinch_and_fires_once_until_release() {
        let mut click = GameClick::default();
        assert!(!click.feed(0.30, 0.12, true, 0));
        assert!(!click.feed(0.30, 0.68, false, 25));
        assert!(!click.feed(0.40, 0.32, false, 45));
        assert!(!click.feed(0.52, 0.55, false, 65));
        assert!(click.feed(0.52, 0.55, false, 115));
        assert!(!click.feed(0.52, 0.55, false, 190));
        assert!(!click.feed(0.27, 0.12, true, 250));
        assert!(!click.feed(0.49, 0.58, false, 275));
        assert!(click.feed(0.49, 0.58, false, 325));
    }

    #[test]
    fn saved_usb_neutral_restores_the_axes_and_finger_zero() {
        let mut original = Motion::default();
        original.calibrate();
        for i in 0..78 {
            original.feed(crate::simulation::frame(i, false), 1.);
        }
        original.finger_zero[2] = DQuat::from_rotation_x(0.13);
        let json = serde_json::to_string(&original.neutral_settings().unwrap()).unwrap();
        let mut restarted = Motion::default();
        restarted.restore_neutral(serde_json::from_str(&json).unwrap());
        assert!(restarted.restoring());
        for i in 0..78 {
            restarted.feed(crate::simulation::frame(i, false), 1.);
        }
        assert!(restarted.ready());
        assert!(!restarted.restoring());
        assert!((restarted.finger_zero[2].x - original.finger_zero[2].x).abs() < 1e-8);
        assert_eq!(restarted.hand_axes, original.hand_axes);
    }

    #[test]
    fn video_swipe_sends_one_step_and_waits_for_the_return_stroke() {
        let mut swipe = VideoSwipe::default();
        assert_eq!(swipe.feed(0., 0., 0.025, 0), 0);
        assert_eq!(swipe.feed(0.21, 0., 0.025, 210), 1);
        assert_eq!(swipe.feed(0.30, 0., 0.025, 480), 0);
        assert_eq!(swipe.feed(0., -3., 0.025, 520), 0);
        assert_eq!(swipe.feed(0., 0., 0.025, 570), 0);
        assert_eq!(swipe.feed(-0.2, 0., 0.025, 700), -1);
        let mut vertical = VideoSwipe::default();
        let steps: i32 = (0..20).map(|i| vertical.feed(0., 3.2, 0.025, i * 25)).sum();
        assert_eq!(steps, 1);
    }

    #[test]
    fn warm_gyro_bias_does_not_accumulate_at_rest() {
        // The wrist sensor on the glove reports about 894 counts at rest.
        let mut pose = Pose::new(V::Z * 894., V::ZERO, V::new(460., 0., 230.));
        let sample = Sample {
            accel: [0, 0, 894],
            gyro: [0, 0, 27],
            mag: [460, 0, 230],
        };
        for _ in 0..14_400 {
            pose.update(sample, 0.025, 1., Some(0.));
        }
        assert!(pose.bias_settled());
        assert!(pose.rotation().angle_between(DQuat::IDENTITY) < 2_f64.to_radians());
        assert!((pose.bias.z - 27.).abs() < 0.05);
    }

    #[test]
    fn steady_slow_turn_is_not_learned_as_bias() {
        let field = V::new(460., 0., 230.);
        let mut pose = Pose::new(V::Z, V::ZERO, field);
        for i in 1..=600 {
            let angle = (2.5_f64 * f64::from(i) * 0.025).to_radians();
            let mag = DQuat::from_rotation_z(-angle) * field;
            pose.update(
                Sample {
                    accel: [0, 0, 981],
                    gyro: [0, 0, 40],
                    mag: mag.to_array().map(|value| value.round() as i16),
                },
                0.025,
                1.,
                Some(0.),
            );
        }
        assert!(
            pose.rotation()
                .angle_between(DQuat::from_rotation_z(37.5_f64.to_radians()))
                < 1_f64.to_radians()
        );
        assert!(!pose.bias_settled());
    }

    #[test]
    fn held_finger_recovers_from_drift_without_flattening_the_next_bend() {
        let mut motion = Motion::default();
        let mount = SensorMount::from_gravity([V::Z, V::Y], [V::Z, V::Y]).unwrap();
        motion.sensor_mounts[0] = Some(mount);
        let maximum = DQuat::from_rotation_z(0.9);
        motion.set_finger_flex(
            0,
            FingerFlex::from_poses(DQuat::IDENTITY, maximum),
            DQuat::IDENTITY,
        );
        let base = DQuat::from_rotation_x(std::f64::consts::FRAC_PI_2);
        let make_pose = |rotation: DQuat, actual: DQuat| {
            let mut pose = Pose::new(V::Z, V::ZERO, V::X);
            pose.rows = [V::X, V::Y, V::Z].map(|axis| rotation.conjugate() * axis);
            let accel = actual.conjugate() * (V::Z * GRAVITY);
            pose.previous_accel = Some(accel);
            pose.bias_hold = Some(BiasHold {
                accel,
                mag: V::X,
                seconds: 1.,
            });
            pose.settled = 1.;
            pose
        };
        motion.poses[0] = Some(make_pose(base, base));
        motion.poses[1] = Some(make_pose(base * DQuat::from_rotation_z(0.25), base));
        motion.directions[0] = Some(base * V::Y);
        motion.directions[1] = Some(base * V::Y);
        assert!(motion.measured_flex(0).unwrap().0 > 0.2);
        for _ in 0..1200 {
            motion.correct_finger_drift(0, 0.025);
        }
        assert!(motion.measured_flex(0).unwrap().0.abs() < 0.01);
        let mut moving = make_pose(
            base * DQuat::from_rotation_z(0.70),
            base * DQuat::from_rotation_z(0.45),
        );
        moving.bias_hold = None;
        motion.poses[1] = Some(moving);
        motion.correct_finger_drift(0, 0.025);
        assert!((motion.measured_flex(0).unwrap().0 - 0.51).abs() < 0.025);
    }

    fn trace(gyro: V, dt_ms: u32) -> DVec2 {
        let mut motion = Motion::default();
        motion.extended = [
            Some(false),
            Some(true),
            Some(false),
            Some(false),
            Some(false),
        ];
        motion.directions[0] = Some(V::Y);
        let mut rates = [(V::ZERO, V::ZERO); CHANNELS];
        rates[0].0 = gyro;
        // Moving the fingertip or translating the hand should not steer the pointer.
        rates[2] = (V::Z * 2., V::X * 8.);
        let mut sum = DVec2::ZERO;
        for ms in (0..=1000).step_by(dt_ms as usize) {
            let a = motion.gesture(ms, f64::from(dt_ms) / 1000., rates, 1.);
            sum += DVec2::new(a.dx, a.dy);
        }
        sum
    }

    #[test]
    fn wrist_pointing_respects_axes_and_sample_rate() {
        assert_eq!(trace(V::ZERO, 20), DVec2::ZERO);
        assert_eq!(trace(V::Y, 20), DVec2::ZERO);
        let right = trace(-V::Z, 20);
        assert!(right.x > 500. && right.y.abs() < 0.1);
        assert!(right.distance(trace(-V::Z, 40)) < right.length() * 0.02);
        let up = trace(V::X, 20);
        assert!(up.y < -500. && up.x.abs() < 0.1);
    }

    #[test]
    fn desk_pointer_ignores_the_return_motion_and_resumes_after_settling() {
        let mut motion = Motion::default();
        motion.extended = [
            Some(false),
            Some(true),
            Some(false),
            Some(false),
            Some(false),
        ];
        let mut sample = |stamp: u32, pitch: f64, gyro: V| {
            let rotation = DQuat::from_rotation_x(pitch.to_radians());
            let mut wrist = Pose::new(V::Z, V::ZERO, V::X);
            wrist.rows = [V::X, V::Y, V::Z].map(|axis| rotation.conjugate() * axis);
            motion.poses[0] = Some(wrist);
            motion.directions[0] = Some(rotation * V::Y);
            let mut rates = [(V::ZERO, V::ZERO); CHANNELS];
            rates[0].0 = gyro;
            let action = motion.gesture(stamp, 0.025, rates, 1.);
            DVec2::new(action.dx, action.dy)
        };
        assert_eq!(sample(0, 0., V::ZERO), DVec2::ZERO);
        assert!(sample(50, 9., V::X).y < 0.);
        assert_eq!(sample(75, 28., V::X), DVec2::ZERO);
        assert_eq!(sample(100, 19., -V::X), DVec2::ZERO);
        assert_eq!(sample(125, 10., -V::X), DVec2::ZERO);
        assert_eq!(sample(150, 0., V::ZERO), DVec2::ZERO);
        assert_eq!(sample(225, 0., -V::X), DVec2::ZERO);
        for stamp in (250..=350).step_by(25) {
            assert_eq!(sample(stamp, 0., V::ZERO), DVec2::ZERO);
        }
        assert!(sample(375, 0., -V::Z).x > 0.);
    }

    #[test]
    fn desk_pointer_rejects_a_quick_level_lift() {
        let mut pointer = DeskPointer::default();
        for ms in (0..100).step_by(25) {
            pointer.update(1., 0.1, 0.7, 0.025, ms);
        }
        assert!(!pointer.paused);
        for ms in (100..175).step_by(25) {
            pointer.update(1., 0.1, 4., 0.025, ms);
        }
        assert!(pointer.paused);
        for ms in (175..275).step_by(25) {
            pointer.update(1., 0.3, -3., 0.025, ms);
        }
        assert!(pointer.paused);
        for ms in (275..=375).step_by(25) {
            pointer.update(1., 0., 0., 0.025, ms);
        }
        assert!(!pointer.paused);
    }

    #[test]
    fn pointed_up_wrist_has_finite_consistent_screen_axes() {
        for angle in [0_f64, 45., 80., 89.9, 90., 95., 105.] {
            let aim = DQuat::from_rotation_x(angle.to_radians()) * V::Y;
            let right = pointing_rate(aim, V::X, aim.cross(V::X));
            let up = pointing_rate(aim, V::X, V::X);
            assert!(right.distance(DVec2::X) < 1e-8, "{angle}: {right:?}");
            assert!(up.distance(-DVec2::Y) < 1e-8, "{angle}: {up:?}");
            assert!(pointing_rate(aim, V::X, aim).length() < 1e-8);
        }
    }

    #[test]
    fn lifting_and_holding_all_six_sensors_keeps_the_finger_bend_separate() {
        fn orientation(tick: u16, channel: usize) -> DQuat {
            let lift = ((f64::from(tick) - 80.) / 38.).clamp(0., 1.);
            let lift = lift * lift * (3. - 2. * lift);
            let wrist = DQuat::from_rotation_x(78_f64.to_radians() * lift)
                * DQuat::from_rotation_y(32_f64.to_radians() * lift);
            let flex = if channel == 2 {
                ((f64::from(tick) - 175.) / 24.).clamp(0., 1.) * -12_f64.to_radians()
            } else {
                0.
            };
            wrist * DQuat::from_rotation_x(flex) * DQuat::from_rotation_y(0.3 * channel as f64)
        }
        let quantize = |value: V| value.to_array().map(|axis| axis.round() as i16);
        let mut motion = Motion::default();
        let bend = DQuat::from_rotation_x(-12_f64.to_radians());
        motion.set_finger_flex(
            1,
            FingerFlex::from_poses(DQuat::IDENTITY, bend),
            DQuat::IDENTITY,
        );
        motion.calibrate();
        for i in 0..250u16 {
            let samples = std::array::from_fn(|channel| {
                let pose = orientation(i, channel);
                let change = pose * orientation(i.saturating_sub(1), channel).conjugate();
                let (axis, angle) = change.to_axis_angle();
                // Angle error during a lift has a small norm error but a large directional error.
                let acceleration = if (86..110).contains(&i) {
                    V::X * (3.1 + 0.2 * channel as f64)
                } else {
                    V::ZERO
                };
                let local = pose.conjugate();
                Some(Sample {
                    accel: quantize((local * (V::Z * GRAVITY + acceleration)) * 100.),
                    gyro: quantize((local * axis) * (angle.to_degrees() * 50. * 16.)),
                    mag: quantize(local * V::new(450., 0., 275.)),
                })
            });
            let action = motion.feed(
                Frame {
                    sequence: i,
                    millis: u32::from(i) * 20,
                    samples,
                    biased: ALL,
                    flags: 0,
                    battery_mv: 3900,
                },
                1.,
            );
            if (80..175).contains(&i) {
                assert!(motion.ready());
                assert!(
                    motion.measured_flex(1).unwrap().0.abs() < 0.16,
                    "false flex at {i}"
                );
                assert_eq!(action.wheel, 0);
            }
        }
        let (wrist, _, fingers) = motion.hand_pose().unwrap();
        assert!(wrist.angle_between(orientation(249, 0).as_quat()).abs() < 0.055);
        assert!(fingers[1].unwrap().x > 1.8);
        assert!(fingers[2].unwrap().length() < 0.09);
    }

    #[test]
    fn palm_roll_and_fold_past_ninety_degrees_are_independent() {
        let mut motion = Motion::default();
        let roll = DMat3::from_rotation_y(1.7);
        let mut palm = Pose::new(V::Z, V::ZERO, V::X);
        palm.rows = [V::X, V::Y, V::Z].map(|axis| roll.transpose() * axis);
        motion.poses[0] = Some(palm);
        motion.directions[0] = Some(roll * V::Y);
        motion.directions[3] = Some(roll * DMat3::from_rotation_x(-2.2) * V::Y);
        let (orientation, _, fingers) = motion.hand_pose().unwrap();
        assert!((orientation * glam::Vec3::Z).distance((roll * V::Z).as_vec3()) < 0.0001);
        assert!(fingers[2].unwrap().distance(Vec2::new(2.2, 0.)) < 0.0001);
        assert!(fingers[1].is_none());
    }

    #[test]
    fn learned_finger_curls_with_small_travel_even_when_wrist_turns() {
        let mut motion = Motion::default();
        let wrist_mount = DMat3::from_rotation_z(0.7);
        let finger_mount = DMat3::from_rotation_y(-0.4);
        let wrist = DMat3::from_rotation_y(0.9);
        let small_bend = DMat3::from_rotation_z(0.2);
        let axes = [V::X, V::Y, V::Z];
        let pose = |mount: DMat3, rotation: DMat3| Pose {
            reference: mount,
            rows: axes.map(|axis| mount * rotation.transpose() * axis),
            bias: V::ZERO,
            magnetic_field: V::ZERO,
            accel_scale: 0.01,
            filtered_mag: None,
            previous_accel: None,
            settled: 0.,
            bias_hold: None,
        };
        motion.poses[0] = Some(pose(wrist_mount, wrist));
        motion.poses[2] = Some(pose(finger_mount, wrist * small_bend));
        motion.poses[3] = Some(pose(finger_mount, wrist));
        motion.directions[0] = Some(wrist * V::Y);
        motion.directions[2] = Some(wrist * small_bend * V::Y);
        motion.directions[3] = Some(wrist * V::Y);
        let bend = motion.relative_finger(1).unwrap();
        let learned = FingerFlex::from_poses(DQuat::IDENTITY, bend).unwrap();
        motion.set_finger_flex(1, Some(learned), DQuat::IDENTITY);
        let (_, _, fingers) = motion.hand_pose().unwrap();
        assert!(fingers[1].unwrap().x > 2.);
        assert!(fingers[2].unwrap().length() < 0.0001);
        motion.poses[2] = Some(pose(finger_mount, wrist));
        assert!(motion.measured_flex(1).unwrap().0.abs() < 0.0001);
    }

    #[test]
    fn mount_alignment_is_applied_by_neutral_calibration_not_pointer_heading() {
        let mount = DQuat::from_rotation_z(1.05);
        let tilted = V::new(0.3, 0.9, 0.4).normalize();
        let learned_mount =
            SensorMount::from_gravity([V::Z, tilted], [V::Z, mount.conjugate() * tilted]).unwrap();
        let mut motion = Motion::default();
        motion.sensor_mounts[0] = Some(learned_mount);
        let flex = FingerFlex::from_poses(DQuat::IDENTITY, DQuat::from_rotation_x(-0.45)).unwrap();
        motion.set_finger_flex(0, Some(flex), DQuat::IDENTITY);
        motion.calibrate();
        for i in 0..80u16 {
            let sample = Sample {
                accel: [0, 0, 981],
                gyro: [0; 3],
                mag: [460, 0, 230],
            };
            motion.feed(
                Frame {
                    sequence: i,
                    millis: u32::from(i) * 20,
                    samples: [Some(sample); CHANNELS],
                    biased: ALL,
                    flags: 0,
                    battery_mv: 3900,
                },
                1.,
            );
        }
        assert!(motion.ready());
        let before = motion.poses[1].unwrap().reference;
        assert!(DQuat::from_mat3(&before).angle_between(mount.conjugate()) < 1e-8);
        assert!((motion.finger_flex[0].unwrap().axis() - mount * flex.axis()).length() < 1e-8);
        assert!(motion.finger_flex[0].unwrap().aligned());

        let mut wrist = motion.poses[0].unwrap();
        wrist.rows = [V::X, V::Y, V::Z].map(|axis| DQuat::from_rotation_y(0.58) * axis);
        motion.poses[0] = Some(wrist);
        let view = motion.hand_pose().unwrap();
        assert!(motion.align_heading());
        assert_eq!(motion.poses[1].unwrap().reference, before);
        let after = motion.hand_pose().unwrap();
        assert_eq!(view, after);
    }

    #[test]
    fn same_finger_curl_across_yaw_pitch_and_inverted_wrist() {
        let mut motion = Motion::default();
        let bend = DQuat::from_rotation_x(-0.50);
        motion.set_finger_flex(
            2,
            FingerFlex::from_poses(DQuat::IDENTITY, bend),
            DQuat::IDENTITY,
        );
        let reference = DMat3::IDENTITY;
        let angles = [
            (0., 0., 0.),
            (1.2, 0.8, 0.),
            (-1.6, -1.5, 0.5),
            (2.7, -1.75, 2.9),
        ];
        for (yaw, pitch, roll) in angles {
            let wrist = DQuat::from_euler(glam::EulerRot::ZXY, yaw, pitch, roll);
            let pose = |orientation: DQuat| Pose {
                rows: [V::X, V::Y, V::Z].map(|axis| orientation.conjugate() * axis),
                ..Pose::new(V::Z, V::ZERO, V::X)
            };
            motion.poses[0] = Some(pose(wrist));
            motion.poses[3] = Some(pose(wrist * bend));
            motion.directions[0] = Some(wrist * V::Y);
            motion.directions[3] = Some(wrist * bend * V::Y);
            assert_eq!(motion.poses[0].unwrap().reference, reference);
            let (rotation, _, fingers) = motion.hand_pose().unwrap();
            assert!((rotation * glam::Vec3::Y).distance((wrist * V::Y).as_vec3()) < 1e-5);
            assert!((fingers[2].unwrap().x - 124_f32.to_radians()).abs() < 1e-5);
            assert!(fingers[2].unwrap().y.abs() < 1e-5);
        }
    }

    #[test]
    fn wrist_heading_correction_does_not_bend_a_mounted_finger() {
        let reference = V::new(460., 0., 230.);
        let mut wrist = Pose::new(V::Z, V::ZERO, reference);
        let mut finger = wrist;
        let mut motion = Motion::default();
        motion.directions[0] = Some(V::Y);
        motion.directions[1] = Some(V::Y);
        for _ in 0..180 {
            let wrist_sample = Sample {
                accel: [0, 0, 981],
                gyro: [0; 3],
                mag: [436, 147, 230],
            };
            let finger_sample = Sample {
                mag: [460, 0, 230],
                ..wrist_sample
            };
            let update = wrist.update(wrist_sample, 0.025, 1., None);
            finger.update(
                finger_sample,
                0.025,
                update.gravity_trust,
                Some(update.yaw_adjustment),
            );
            motion.poses[0] = Some(wrist);
            motion.poses[1] = Some(finger);
            assert!(
                motion
                    .relative_finger(0)
                    .unwrap()
                    .angle_between(DQuat::IDENTITY)
                    < 1e-6
            );
        }
        assert!(wrist.rotation().angle_between(DQuat::IDENTITY) > 0.1);
    }

    #[test]
    fn anatomical_heading_uses_agreeing_fingers_with_a_sideways_board() {
        let hinges = [
            Some(-V::Y),
            Some(V::new(0.06, -0.98, 0.12).normalize()),
            Some(V::X),
        ];
        assert!(hand_right(hinges, V::X).dot(V::Y) > 0.99);
        assert_eq!(hand_right([None, hinges[1], hinges[2]], V::X), V::X);
    }

    #[test]
    fn lift_calibration_finds_forward_with_wrist_board_mounted_sideways() {
        let wrist_mount = DQuat::from_rotation_z(std::f64::consts::FRAC_PI_2);
        let mut motion = Motion::default();
        let surfaces: [DQuat; CHANNELS] = std::array::from_fn(|i| {
            if i == 0 {
                wrist_mount
            } else {
                DQuat::from_rotation_y(i as f64 * 0.30)
            }
        });
        let sample = |up: V, channel: usize| {
            let local = |v: V| {
                (surfaces[channel] * v)
                    .to_array()
                    .map(|axis| axis.round() as i16)
            };
            Some(Sample {
                accel: local(up * 981.),
                mag: local(V::new(460., 0., 230.)),
                gyro: [0; 3],
            })
        };
        let frame = |i: u16, up: V| Frame {
            sequence: i,
            millis: u32::from(i) * 20,
            samples: std::array::from_fn(|channel| sample(up, channel)),
            biased: ALL,
            flags: 0,
            battery_mv: 3900,
        };
        motion.calibrate();
        for i in 0..80 {
            motion.feed(frame(i, V::Z), 1.);
        }
        let lifted = DQuat::from_rotation_x(-0.75) * V::Z;
        let calibration = (80..145)
            .find_map(|i| motion.capture_mounts(frame(i, lifted)))
            .unwrap();
        assert!(V::from_array(calibration.forward).dot(wrist_mount * V::Y) > 0.999);
        motion.apply_mounts(calibration);
        motion.calibrate();
        for i in 145..225 {
            motion.feed(frame(i, V::Z), 1.);
        }
        assert!(motion.ready());
        assert!(motion.hand_axes.y_axis.dot(V::Y) > 0.999);
    }
}
