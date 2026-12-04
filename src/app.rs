use crate::{
    audio::Microphone,
    finger_calibration::{FingerWizard, PinchWizard},
    gestures::{GESTURES, Gestures},
    input::SystemInput,
    motion::{Action, Calibration, HandPose, Motion, Swipe, TwoFingerMode},
    profiles::{Kind, Profile, Profiles, SUBWAY_ID, TIKTOK_ID},
    protocol::{ALL, Frame},
    simulation::Training,
    source::{Event, Source, Stream},
    view,
};
use eframe::egui;
use std::{
    collections::VecDeque,
    fs::File,
    io::{self, BufWriter, Write},
    time::{Duration, Instant},
};

pub const STALE: Duration = Duration::from_millis(350);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Monitor,
    Profiles,
    Training,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FullCalibration {
    Flat,
    Neutral,
    Tilt,
    ReturnFlat,
    ReturnNeutral,
    Fingers,
    Save,
    Done,
}

pub struct AirGlove {
    pub page: Page,
    pub source: Source,
    stream: Option<Stream>,
    pub status: String,
    pub message: String,
    pub motion: Motion,
    pub hand: HandPose,
    pub hand_expanded: bool,
    pub hand_side_view: bool,
    pub finger_setup_open: bool,
    pub finger_wizard: Option<FingerWizard>,
    pub pinch_wizard: Option<PinchWizard>,
    pub mount_capture: bool,
    pub full_calibration: Option<FullCalibration>,
    last_draw: Instant,
    fps_since: Instant,
    draws: u32,
    pub fps: u32,
    gestures: Gestures,
    pub profiles: Profiles,
    pub edit: Profile,
    pub delete_confirm: bool,
    pub training: Training,
    training_started: Instant,
    armed: bool,
    input: SystemInput,
    pub latest: Option<Frame>,
    pub lost: u64,
    pub received: VecDeque<Instant>,
    last_received: Option<Instant>,
    last_complete: Option<Instant>,
    moving_at: Option<Instant>,
    pub cursor: [f32; 2],
    pub displayed_cursor: [f32; 2],
    pub cursor_aspect: f32,
    pub wheel: i32,
    pub last_gesture: String,
    pub activities: VecDeque<String>,
    pub sensitivity: f64,
    pub port: String,
    pub address: String,
    pub recording: Option<(BufWriter<File>, u64)>,
    pub ended: bool,
    pub mic_enabled: bool,
    mic: Option<Microphone>,
}

impl AirGlove {
    pub fn new(ctx: &egui::Context, source: Source) -> Self {
        let profiles = Profiles::load();
        let initial = profiles.current().clone();
        let mut app = Self {
            page: Page::Monitor,
            source: Source::Demo,
            stream: None,
            status: String::new(),
            message: String::new(),
            motion: Motion::default(),
            hand: HandPose::default(),
            hand_expanded: false,
            hand_side_view: false,
            finger_setup_open: false,
            finger_wizard: None,
            pinch_wizard: None,
            mount_capture: false,
            full_calibration: None,
            last_draw: Instant::now(),
            fps_since: Instant::now(),
            draws: 0,
            fps: 0,
            gestures: Gestures::default(),
            edit: initial,
            profiles,
            delete_confirm: false,
            training: Training::default(),
            training_started: Instant::now(),
            armed: false,
            input: SystemInput::default(),
            latest: None,
            received: VecDeque::new(),
            lost: 0,
            last_received: None,
            last_complete: None,
            moving_at: None,
            cursor: [0.5; 2],
            displayed_cursor: [0.5; 2],
            cursor_aspect: 1.,
            wheel: 0,
            last_gesture: "Жесты пока не распознаны".into(),
            activities: VecDeque::new(),
            sensitivity: 1.,
            port: String::new(),
            address: String::new(),
            recording: None,
            ended: false,
            mic_enabled: false,
            mic: None,
        };
        if let Source::Usb(port) = &source {
            app.port.clone_from(port);
        }
        if let Source::Bluetooth(address) = &source {
            app.address.clone_from(address);
        }
        app.select(ctx, source);
        app
    }

    pub fn select(&mut self, ctx: &egui::Context, source: Source) {
        self.disarm();
        self.finish_record();
        self.stream = None;
        self.source = source.clone();
        self.ended = false;
        self.reset();
        self.status = "Подготовка источника…".into();
        self.refresh_mic();
        match Stream::start(source, ctx.clone(), self.profiles.data.usb_layout) {
            Ok(stream) => self.stream = Some(stream),
            Err(error) => {
                self.status = format!("Не удалось открыть источник · {error}");
                self.ended = true;
            }
        }
    }

    fn reset(&mut self) {
        self.reset_motion();
        self.hand = HandPose::default();
        self.gestures = Gestures::default();
        self.latest = None;
        self.last_received = None;
        self.last_complete = None;
        self.moving_at = None;
        self.received.clear();
        self.lost = 0;
        self.cursor = [0.5; 2];
        self.displayed_cursor = self.cursor;
        self.wheel = 0;
        self.activities.clear();
        self.last_gesture = "Жесты пока не распознаны".into();
        if !self.source.live() {
            self.motion.calibrate();
        }
    }

    fn reset_motion(&mut self) {
        self.motion = Motion::default();
        if matches!(self.source, Source::Usb(_)) {
            self.motion.finger_flex = self.profiles.data.finger_flex;
            self.motion.sensor_mounts = self.profiles.data.sensor_mounts;
            self.motion.measured_forward = self.profiles.data.measured_forward;
            if let Some(saved) = &self.profiles.data.usb_neutral {
                self.motion.restore_neutral(saved.clone());
            }
        }
        self.finger_wizard = None;
        self.pinch_wizard = None;
        self.mount_capture = false;
        self.full_calibration = None;
    }

    pub fn refresh_mic(&mut self) {
        self.mic = None;
        if self.mic_enabled && self.source.live() {
            match Microphone::open() {
                Ok(mic) => self.mic = Some(mic),
                Err(error) => self.message = format!("Микрофон недоступен · {error}"),
            }
        }
    }

    pub fn armed(&self) -> bool {
        self.armed
    }

    pub fn can_arm(&self, now: Instant) -> bool {
        self.page == Page::Monitor
            && self.source.live()
            && !self.ended
            && self.motion.ready()
            && self.finger_wizard.is_none()
            && self.pinch_wizard.is_none()
            && !self.mount_capture
            && !self.full_calibration_active()
            && self
                .last_received
                .is_some_and(|stamp| now.saturating_duration_since(stamp) < STALE)
    }

    pub fn live_mask(&self) -> Option<u8> {
        self.last_received
            .filter(|t| t.elapsed() < STALE)
            .and_then(|_| self.latest.map(|frame| frame.valid()))
    }

    fn animate(&mut self, now: Instant) {
        let dt = now.saturating_duration_since(self.last_draw).as_secs_f32();
        self.last_draw = now;
        let blend = -(-dt / 0.011).exp_m1();
        let pinch = if self.live_mask() == Some(ALL) {
            self.motion.pinch_closure()
        } else {
            0.
        };
        self.hand.pinch += (pinch - self.hand.pinch) * -(-dt / 0.024).exp_m1();
        for (shown, target) in self.displayed_cursor.iter_mut().zip(self.cursor) {
            *shown += (target - *shown) * blend;
        }
        self.draws += 1;
        let interval = now.duration_since(self.fps_since).as_secs_f32();
        if interval >= 1. {
            self.fps = (self.draws as f32 / interval).round() as u32;
            self.fps_since = now;
            self.draws = 0;
        }
        if self.live_mask().is_some()
            && let Some((rotation, palm_rotation, fingers)) = self.motion.hand_pose()
        {
            let blend = -(-dt / 0.016).exp_m1();
            self.hand.rotation = self.hand.rotation.slerp(rotation, blend);
            self.hand.palm_rotation = self.hand.palm_rotation.slerp(palm_rotation, blend);
            for (angle, target) in self.hand.fingers.iter_mut().zip(fingers) {
                if let Some(target) = target {
                    *angle = angle.lerp(target, blend);
                }
            }
        }
    }

    pub fn toggle_input(&mut self) {
        if self.armed {
            self.disarm();
        } else if self.can_arm(Instant::now()) && !SystemInput::escape() {
            self.armed = true;
            self.message = "Системный ввод включён. Esc отключает управление.".into();
        }
    }

    pub fn disarm(&mut self) {
        if self.armed {
            self.message = "Системный ввод отключён.".into();
        }
        self.armed = false;
        if let Err(error) = self.input.release(None) {
            self.message = error.to_string();
        }
    }

    fn input_failed(&mut self, error: io::Error) {
        self.disarm();
        self.message = error.to_string();
    }

    pub fn calibrate(&mut self, ctx: &egui::Context) {
        self.disarm();
        self.finger_wizard = None;
        self.pinch_wizard = None;
        self.mount_capture = false;
        self.full_calibration = None;
        if self.ended && matches!(self.source, Source::Replay(_)) {
            self.select(ctx, self.source.clone());
        } else {
            self.motion.calibrate();
            self.gestures = Gestures::default();
            self.message = "Положите кисть горизонтально и выпрямите пальцы.".into();
        }
    }

    pub fn full_calibration_active(&self) -> bool {
        self.full_calibration
            .is_some_and(|step| step != FullCalibration::Done)
    }

    pub fn open_full_calibration(&mut self) {
        self.disarm();
        self.pinch_wizard = None;
        self.finger_setup_open = false;
        self.finger_wizard = None;
        self.mount_capture = false;
        self.full_calibration = Some(FullCalibration::Flat);
    }

    pub fn start_full_neutral(&mut self) {
        if self.live_mask() != Some(ALL) {
            return;
        }
        self.full_calibration = match self.full_calibration {
            Some(FullCalibration::Flat) => Some(FullCalibration::Neutral),
            Some(FullCalibration::ReturnFlat) => Some(FullCalibration::ReturnNeutral),
            _ => return,
        };
        self.motion.calibrate();
        self.gestures = Gestures::default();
    }

    pub fn close_full_calibration(&mut self) {
        let unfinished = self.full_calibration_active();
        self.full_calibration = None;
        self.mount_capture = false;
        self.finger_wizard = None;
        if unfinished {
            self.reset_motion();
            self.gestures = Gestures::default();
        }
    }

    pub fn align(&mut self) {
        self.disarm();
        self.finger_wizard = None;
        self.message = if self.motion.align_heading() {
            self.gestures = Gestures::default();
            "Направление кисти задано.".into()
        } else {
            "Приподнимите выпрямленную кисть на 25–45° и повторите.".into()
        };
        if self.motion.ready() {
            self.save_neutral();
        }
    }

    fn save_neutral(&mut self) {
        if matches!(self.source, Source::Usb(_))
            && let Some(settings) = self.motion.calibration_settings()
        {
            match self.profiles.save_calibration(settings) {
                Ok(()) => self.message = "Калибровка сохранена для всех профилей.".into(),
                Err(error) => self.message = format!("Не удалось сохранить калибровку · {error}"),
            }
        }
    }

    pub fn finish_full_calibration(&mut self) {
        let result = self
            .motion
            .calibration_settings()
            .ok_or_else(|| io::Error::other("Дождитесь сигнала от всех шести датчиков"))
            .and_then(|settings| self.profiles.save_calibration(settings));
        match result {
            Ok(()) => {
                self.full_calibration = Some(FullCalibration::Done);
                self.message = "Калибровка сохранена для всех профилей.".into();
            }
            Err(error) => {
                self.full_calibration = Some(FullCalibration::Save);
                self.message = format!("Не удалось сохранить калибровку · {error}");
            }
        }
    }

    pub fn tiktok(&self) -> bool {
        self.profiles.current().id == TIKTOK_ID
    }

    pub fn subway(&self) -> bool {
        self.profiles.current().id == SUBWAY_ID
    }

    pub fn toggle_pinch_setup(&mut self) {
        if self.pinch_wizard.take().is_some() {
            self.message = "Настройка щипка отменена.".into();
        } else if self.can_arm(Instant::now()) && matches!(self.source, Source::Usb(_)) {
            self.disarm();
            self.pinch_wizard = Some(PinchWizard::default());
        }
    }

    pub fn open_subway(&mut self) {
        self.disarm();
        let result = self.profiles.activate_subway().and_then(|()| {
            std::process::Command::new("explorer.exe")
                .arg("https://poki.com/en/g/subway-surfers")
                .spawn()
        });
        self.message = match result {
            Ok(_) if self.can_arm(Instant::now()) && !SystemInput::escape() => {
                self.armed = true;
                "Subway Surfers открыт. Системный ввод включён. Esc выключает управление.".into()
            }
            Ok(_) => "Subway Surfers открыт. Для управления нужна готовая калибровка.".into(),
            Err(error) => format!("Не удалось открыть Subway Surfers · {error}"),
        };
    }

    pub fn open_tiktok(&mut self) {
        let was_armed = self.armed();
        self.disarm();
        if let Err(error) = self.profiles.activate_tiktok() {
            self.message = format!("Не удалось выбрать профиль TikTok · {error}");
        } else {
            if was_armed && self.can_arm(Instant::now()) && !SystemInput::escape() {
                self.armed = true;
            }
            match std::process::Command::new("explorer.exe")
                .arg("https://www.tiktok.com/")
                .spawn()
            {
                Ok(_) => {
                    self.message = if self.armed {
                        "TikTok открыт. Системный ввод включён."
                    } else {
                        "TikTok открыт. Для перелистывания включите системный ввод."
                    }
                    .into()
                }
                Err(error) => self.message = format!("Не удалось открыть TikTok · {error}"),
            }
        }
    }

    pub fn start_finger_setup(&mut self, finger: usize, all: bool) {
        if self.motion.ready() && self.live_mask() == Some(ALL) {
            self.disarm();
            self.mount_capture = false;
            self.gestures = Gestures::default();
            self.finger_wizard = Some(FingerWizard::new(finger, all));
        }
    }

    pub fn start_mount_setup(&mut self) {
        if self.motion.ready() && self.live_mask() == Some(ALL) {
            self.disarm();
            self.gestures = Gestures::default();
            self.finger_wizard = None;
            self.motion.reset_mount_capture();
            self.mount_capture = true;
        }
    }

    pub fn next_finger_setup(&mut self) {
        if let Some(current) = self.finger_wizard.take()
            && current.all
        {
            if current.finger < 4 {
                self.finger_wizard = Some(FingerWizard::new(current.finger + 1, true));
            } else if self.full_calibration == Some(FullCalibration::Fingers) {
                self.finish_full_calibration();
            }
        }
    }

    fn capture_finger(&mut self, stamp: u32) {
        let all_sensors_ready = self.motion.ready();
        let Some(wizard) = &mut self.finger_wizard else {
            return;
        };
        let index = wizard.finger;
        let pose = all_sensors_ready
            .then(|| self.motion.finger_calibration_pose(index))
            .flatten();
        if let Some((flex, zero)) = wizard.feed(stamp, pose) {
            let flex = if self.motion.sensor_mounts[index].is_some() {
                flex.with_aligned_axis()
            } else {
                flex
            };
            self.motion.set_finger_flex(index, Some(flex), zero);
            if self.full_calibration == Some(FullCalibration::Fingers) {
                self.message = "Сгиб записан.".into();
            } else {
                self.save_neutral();
            }
            self.next_finger_setup();
        }
    }

    pub fn open_recording(&mut self, ctx: &egui::Context) {
        self.disarm();
        if let Some(path) = rfd::FileDialog::new()
            .set_title("Открыть запись AirGlove")
            .add_filter("Телеметрия", &["aglog", "txt", "log"])
            .pick_file()
        {
            self.select(ctx, Source::Replay(path));
        }
    }

    pub fn toggle_record(&mut self) {
        if self.recording.is_some() {
            self.finish_record();
            return;
        }
        self.disarm();
        let Some(mut path) = rfd::FileDialog::new()
            .set_title("Записать телеметрию")
            .set_file_name("AirGlove.aglog")
            .add_filter("Запись AirGlove", &["aglog"])
            .save_file()
        else {
            return;
        };
        if path.extension().is_none() {
            path.set_extension("aglog");
        }
        match File::options().write(true).create_new(true).open(path) {
            Ok(file) => {
                self.recording = Some((BufWriter::new(file), 0));
                self.message = "Запись началась.".into();
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                self.message = "Файл уже существует. Выберите другое имя.".into()
            }
            Err(error) => self.message = format!("Ошибка записи · {error}"),
        }
    }

    fn finish_record(&mut self) {
        if let Some((mut output, count)) = self.recording.take() {
            self.message = match output.flush().and_then(|_| output.get_ref().sync_all()) {
                Ok(()) => format!("Запись сохранена · кадров {count}"),
                Err(error) => format!("Ошибка записи · {error}"),
            };
        }
    }

    pub fn set_page(&mut self, page: Page) {
        if self.page != page {
            self.disarm();
            self.pinch_wizard = None;
            self.close_full_calibration();
            self.page = page;
            self.delete_confirm = false;
        }
    }

    pub fn change_profile(&mut self, id: &str, persist: bool) {
        self.disarm();
        if persist {
            if let Err(error) = self.profiles.activate(id) {
                self.message = format!("Ошибка сохранения · {error}");
            }
        } else {
            self.profiles.preview(id);
        }
    }

    pub fn practice(&mut self, ctx: &egui::Context) {
        let id = self
            .profiles
            .data
            .profiles
            .iter()
            .find(|profile| profile.id == "invoker")
            .map(|profile| profile.id.clone());
        if let Some(id) = id {
            self.change_profile(&id, false);
        }
        self.training = Training::default();
        self.training_started = Instant::now();
        self.select(ctx, Source::Practice);
    }

    fn receive(&mut self, frame: Frame, stamp: Instant, now: Instant) {
        if now.saturating_duration_since(stamp) >= STALE {
            self.disarm();
            self.reset_motion();
            self.gestures = Gestures::default();
            return;
        }
        if let Some(previous) = self.latest {
            let gap = frame.sequence.wrapping_sub(previous.sequence);
            if gap == 0 && frame.millis == previous.millis {
                return;
            }
            if (2..0x8000).contains(&gap) {
                self.lost += u64::from(gap - 1);
            }
        }
        if self
            .last_received
            .is_some_and(|last| stamp.saturating_duration_since(last) >= STALE)
        {
            self.disarm();
            if self.source.live() {
                self.reset_motion();
                self.gestures = Gestures::default();
            }
        }
        self.latest = Some(frame);
        self.last_received = Some(stamp);
        self.received.push_back(stamp);
        if let Some((writer, count)) = &mut self.recording {
            match frame.write(writer) {
                Ok(()) => *count += 1,
                Err(error) => {
                    self.finish_record();
                    self.message = format!("Ошибка записи · {error}");
                }
            }
        }
        if matches!(self.source, Source::Demo)
            && !matches!(
                self.motion.calibration,
                Calibration::Collecting | Calibration::Ready
            )
            && frame.valid() == ALL
        {
            self.motion.calibrate();
        }
        self.motion.calibrating_finger = self.finger_wizard.as_ref().map(|wizard| wizard.finger);
        self.motion.pinch_pose = if matches!(self.source, Source::Usb(_)) {
            self.profiles.data.pinch_pose
        } else {
            None
        };
        self.motion.set_two_finger_mode(if self.subway() {
            TwoFingerMode::Game
        } else if self.tiktok() {
            TwoFingerMode::Video
        } else {
            TwoFingerMode::Scroll
        });
        let previous_calibration = self.motion.calibration;
        let restoring = self.motion.restoring();
        let action = self.motion.feed(frame, self.sensitivity);
        if let Some(wizard) = &mut self.pinch_wizard {
            let sample = self
                .motion
                .ready()
                .then(|| self.motion.pinch_sample())
                .flatten();
            if let Some(pose) = wizard.feed(frame.millis, sample) {
                self.pinch_wizard = None;
                self.message = match self.profiles.save_pinch(pose) {
                    Ok(()) => "Щипок сохранён. Теперь можно включить системный ввод.".into(),
                    Err(error) => format!("Не удалось сохранить щипок · {error}"),
                };
            } else if !self.subway() {
                self.pinch_wizard = None;
            }
            return;
        }
        if previous_calibration == Calibration::Collecting
            && self.motion.calibration == Calibration::Ready
            && !restoring
            && !self.full_calibration_active()
        {
            self.save_neutral();
        }
        if matches!(
            self.full_calibration,
            Some(FullCalibration::Neutral | FullCalibration::ReturnNeutral)
        ) {
            match self.motion.calibration {
                Calibration::Ready if self.full_calibration == Some(FullCalibration::Neutral) => {
                    self.full_calibration = Some(FullCalibration::Tilt);
                    self.start_mount_setup();
                    return;
                }
                Calibration::Ready => {
                    self.full_calibration = Some(FullCalibration::Fingers);
                    self.start_finger_setup(0, true);
                    return;
                }
                Calibration::Failed | Calibration::Partial => {
                    self.full_calibration =
                        Some(if self.full_calibration == Some(FullCalibration::Neutral) {
                            FullCalibration::Flat
                        } else {
                            FullCalibration::ReturnFlat
                        });
                    self.message =
                        "Не удалось записать ровную позу. Попробуйте удержать кисть неподвижно."
                            .into();
                }
                _ => {}
            }
        }
        if self.mount_capture {
            if self.motion.calibration != Calibration::Ready {
                self.mount_capture = false;
                if self.full_calibration == Some(FullCalibration::Tilt) {
                    self.full_calibration = Some(FullCalibration::Flat);
                }
                self.message =
                    "Повторите нейтральную калибровку после восстановления связи.".into();
            } else if let Some(calibrated) = self.motion.capture_mounts(frame) {
                self.motion.apply_mounts(calibrated);
                if self.full_calibration == Some(FullCalibration::Tilt) {
                    self.full_calibration = Some(FullCalibration::ReturnFlat);
                }
                self.message =
                    "Оси согласованы. Верните кисть на стол и запишите ровную позу.".into();
                self.mount_capture = false;
            }
            return;
        }
        if self.finger_wizard.is_some() {
            if matches!(self.motion.calibration, Calibration::Ready) {
                self.capture_finger(frame.millis);
            } else {
                self.finger_wizard = None;
                if self.full_calibration == Some(FullCalibration::Fingers) {
                    self.full_calibration = Some(FullCalibration::ReturnFlat);
                }
                self.message =
                    "Повторите нейтральную калибровку после восстановления связи.".into();
            }
            return;
        }
        if self.full_calibration_active() {
            return;
        }
        if self.motion.ready() {
            self.last_complete = Some(stamp);
        } else if self.armed {
            // Release keys immediately but allow an isolated missing packet to recover.
            if self
                .last_complete
                .is_none_or(|t| now.saturating_duration_since(t) >= STALE)
            {
                self.disarm();
                self.message = "Ввод выключен из-за потери сигнала датчика.".into();
            } else if let Err(error) = self.input.release(None) {
                self.input_failed(error);
            }
        }
        let confirm = (self.mic_enabled && self.source.live())
            .then(|| self.mic.as_ref().is_some_and(|mic| mic.confirmed(stamp)));
        let gesture = self.gestures.feed(frame.millis, &self.motion, confirm);
        if self.page != Page::Profiles {
            self.route(gesture, action, stamp, now);
        }
    }

    fn route(&mut self, gesture: Option<usize>, action: Action, stamp: Instant, now: Instant) {
        if let Some(index) = gesture {
            self.dispatch(index, stamp, now);
            if index == 6 {
                return;
            }
        }
        let moving = action.dx.abs() + action.dy.abs() >= 1.;
        if self.profiles.current().binding("motion").action == Kind::Pointer {
            if action.dx != 0. || action.dy != 0. {
                self.apply(action, now);
            }
        } else if moving
            && self.moving_at.is_none_or(|last| {
                stamp.saturating_duration_since(last) >= Duration::from_millis(180)
            })
        {
            self.dispatch(7, stamp, now);
        }
        if moving {
            self.moving_at = Some(stamp);
        }
        if action.wheel != 0 {
            self.dispatch(if action.wheel > 0 { 8 } else { 9 }, stamp, now);
        }
        if let Some(right) = action.click {
            self.dispatch(if right { 11 } else { 10 }, stamp, now);
        }
        if let Some(swipe) = action.swipe {
            let index = match swipe {
                Swipe::Up => 8,
                Swipe::Down => 9,
                Swipe::Left => 12,
                Swipe::Right => 13,
            };
            self.dispatch(index, stamp, now);
        }
    }

    pub fn dispatch(&mut self, index: usize, stamp: Instant, now: Instant) {
        let (key, label) = GESTURES[index];
        let binding = self.profiles.current().binding(key);
        let label = if self.subway() && index == 10 {
            "Щипок"
        } else {
            label
        };
        if binding.action != Kind::None || index < 6 && !self.subway() {
            self.last_gesture = format!("{label} → {}", binding.label());
        }
        match binding.action {
            Kind::Next => {
                if let Err(error) = self.input.release(None) {
                    self.input_failed(error);
                }
                self.moving_at = None;
                self.profiles.cycle();
                self.activity(self.profiles.current().name.clone(), true);
            }
            Kind::Key => {
                if self.page == Page::Training {
                    self.training.feed(
                        &binding.key,
                        stamp
                            .saturating_duration_since(self.training_started)
                            .as_secs_f64(),
                    );
                } else if self.armed
                    && self.can_arm(now)
                    && let Err(error) = self.input.tap(&binding.key, now)
                {
                    self.input_failed(error);
                }
                self.activity(binding.key, true);
            }
            Kind::Left | Kind::Right => self.apply(
                Action {
                    click: Some(binding.action == Kind::Right),
                    ..Action::default()
                },
                now,
            ),
            Kind::Up | Kind::Down => self.apply(
                Action {
                    wheel: if binding.action == Kind::Up { 1 } else { -1 },
                    ..Action::default()
                },
                now,
            ),
            _ => {}
        }
    }

    fn activity(&mut self, label: String, repeat: bool) {
        if !repeat && self.activities.back() == Some(&label) {
            return;
        }
        if self.activities.len() == 6 {
            self.activities.pop_front();
        }
        self.activities.push_back(label);
    }

    fn apply(&mut self, action: Action, now: Instant) {
        self.cursor[0] = (self.cursor[0] + action.dx as f32 / 750.).clamp(0.03, 0.97);
        self.cursor[1] =
            (self.cursor[1] + action.dy as f32 / 750. * self.cursor_aspect).clamp(0.05, 0.95);
        if let Some(right) = action.click {
            self.activity(if right { "ПКМ" } else { "ЛКМ" }.into(), true);
        }
        if action.wheel != 0 {
            self.wheel = self.wheel.saturating_add(action.wheel);
            self.activity(
                if action.wheel > 0 {
                    "Колесо ↑"
                } else {
                    "Колесо ↓"
                }
                .into(),
                true,
            );
        }
        if action.dx.abs() + action.dy.abs() >= 0.75 {
            self.activity("Движение".into(), false);
        }
        if self.armed
            && self.can_arm(now)
            && let Err(error) = self.input.apply(action)
        {
            self.input_failed(error);
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        // Evaluate freshness and Escape before dispatching any queued events.
        let now = Instant::now();
        if self.armed
            && (SystemInput::escape()
                || self
                    .last_complete
                    .is_none_or(|t| now.saturating_duration_since(t) >= STALE))
        {
            self.disarm();
        }
        if let Err(error) = self.input.release(self.armed.then_some(now)) {
            self.input_failed(error);
        }
        if let Some(error) = self.mic.as_ref().and_then(Microphone::error) {
            self.mic = None;
            self.message = format!("Микрофон отключён · {error}");
        }
        for _ in 0..64 {
            let Some(event) = self
                .stream
                .as_ref()
                .and_then(|stream| stream.events.try_recv().ok())
            else {
                break;
            };
            match event {
                Event::Frame(frame, stamp) => self.receive(frame, stamp, Instant::now()),
                Event::Status(status) => self.status = status,
                Event::Reset(status) => {
                    self.disarm();
                    self.reset();
                    self.status = status;
                }
                Event::End(status) => {
                    self.disarm();
                    self.status = status;
                    self.ended = true;
                    self.finish_record();
                }
            }
        }
        while self
            .received
            .front()
            .is_some_and(|stamp| now.saturating_duration_since(*stamp) > Duration::from_secs(1))
        {
            self.received.pop_front();
        }
        self.animate(now);
        if self.page == Page::Monitor && !self.ended && self.live_mask().is_some() {
            ctx.request_repaint();
        } else {
            ctx.request_repaint_after(Duration::from_millis(if self.armed { 10 } else { 250 }));
        }
    }
}

impl eframe::App for AirGlove {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll(ctx);
        view::show(self, ctx);
    }
}

impl Drop for AirGlove {
    fn drop(&mut self) {
        self.disarm();
        self.finish_record();
    }
}
