//! The engine's decisions, without any Windows plumbing: what brightness,
//! colour temperature and dimming each monitor should have, given the
//! user's settings, manual changes, the schedule, the app in front and idle
//! time. Driven by `service.rs` (real PC) or directly (demo, tests, self-test).

use crate::color;
use crate::control::{Controller, Refresh};
use crate::engine::{Cmd, LiveState, MonitorView, ScheduleStatus, Shared};
use crate::model::{
    calibrate, uncalibrate, Backend, Connection, DisplayConfig, DisplayState, Feature, Monitor,
    MonitorKey,
};
use crate::profiles::{self, Foreground, Layers};
use crate::schedule;
use crate::settings::{AppProfile, DimMethod, Settings, KELVIN_NEUTRAL, MIN_BELOW_ZERO};
use crate::timeutil;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// What the outside world looks like at a tick.
#[derive(Clone, Debug, Default)]
pub struct Inputs {
    pub now: i64,
    /// The app in front, when known.
    pub front: Option<Foreground>,
    /// Seconds since the last keyboard or mouse input.
    pub idle_secs: u64,
}

/// What was last sent to a monitor, so that nothing is sent twice.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Applied {
    hw: Option<u32>,
    /// (kelvin, factor in thousandths) of the gamma ramp; `None` = identity.
    ramp: Option<(u32, u32)>,
    alpha: u8,
}

/// Brightness factor for a screen without hardware control: the whole
/// scale is done in software, 100 = untouched, the bottom = a quarter.
pub fn software_factor(value: i32) -> f32 {
    let v = value.clamp(MIN_BELOW_ZERO, 100) as f32;
    let span = (100 - MIN_BELOW_ZERO) as f32;
    0.25 + 0.75 * (v - MIN_BELOW_ZERO as f32) / span
}

/// Changes made by hand while an app profile is active: they win over the
/// profile until it ends, so the slider and the hotkeys always do something.
#[derive(Clone, Debug, Default, PartialEq)]
struct OverProfile {
    brightness: BTreeMap<MonitorKey, i32>,
    /// Night light was switched or its colour changed.
    colour: bool,
}

/// What to put back before Windows shuts down: (monitor, feature, percent).
pub type Restore = Vec<(MonitorKey, Feature, u32)>;

pub struct Core {
    pub shared: Arc<Shared>,
    pub controller: Arc<Controller>,
    displays: Box<dyn DisplayConfig>,
    pub settings: Settings,
    /// The user's brightness per monitor (the base layer).
    pub base: BTreeMap<MonitorKey, i32>,
    /// The schedule is in control (false after a manual change, until the next point).
    pub following: bool,
    last_point: Option<(usize, i64)>,
    /// Night-light temperature asked for by the schedule while following.
    sched_kelvin: Option<u32>,
    sched_status: ScheduleStatus,
    pub profile: Option<(usize, AppProfile)>,
    profile_monitor: Option<MonitorKey>,
    over_profile: OverProfile,
    /// Kept up to date while something temporary (a profile, idle dimming)
    /// is on the screens; read by the service when the session ends.
    pub restore: Arc<Mutex<Restore>>,
    /// Command-line use: only the monitors' own settings, no gamma ramps
    /// (they would be gone again when the command ends).
    pub hardware_only: bool,
    saved_contrast: BTreeMap<MonitorKey, u32>,
    pub idle: bool,
    front: Option<Foreground>,
    applied: BTreeMap<MonitorKey, Applied>,
    gamma_set: BTreeSet<MonitorKey>,
    /// Overlay opacity wanted per monitor (the service creates the windows).
    pub overlays: BTreeMap<MonitorKey, u8>,
    display_list: Vec<DisplayState>,
    /// The display that was primary before the last "make primary".
    primary_before: Option<String>,
    pub running_apps: Option<Vec<String>>,
    last_preset: Option<String>,
    pending_notice: Option<String>,
    /// Set by the controller when its snapshot changed.
    pub changed: Arc<AtomicBool>,
    monitor_count: usize,
    /// The last [`crate::control::MonitorSnapshot::outside`] seen per monitor.
    outside_seen: BTreeMap<MonitorKey, u32>,
    /// Brightness requests sent per monitor.
    sent: BTreeMap<MonitorKey, u32>,
    /// Night light or its colour changed and is not saved yet.
    unsaved: bool,
}

impl Core {
    /// Starts the controller on `backend`. `wake` is called (from the
    /// controller's thread) whenever monitor state changed.
    pub fn new(
        shared: Arc<Shared>,
        backend: Box<dyn Backend>,
        mut displays: Box<dyn DisplayConfig>,
        wake: Box<dyn Fn() + Send>,
    ) -> Core {
        let changed = Arc::new(AtomicBool::new(true));
        let flag = changed.clone();
        let controller = Controller::start(
            backend,
            Box::new(move || {
                flag.store(true, Ordering::SeqCst);
                wake();
            }),
        );
        let settings = shared.settings();
        let display_list = displays.displays();
        let last_preset = shared.live().last_preset;
        Core {
            shared,
            controller: Arc::new(controller),
            displays,
            settings,
            base: BTreeMap::new(),
            following: true,
            last_point: None,
            sched_kelvin: None,
            sched_status: ScheduleStatus::default(),
            profile: None,
            profile_monitor: None,
            over_profile: OverProfile::default(),
            restore: Arc::new(Mutex::new(Vec::new())),
            hardware_only: false,
            saved_contrast: BTreeMap::new(),
            idle: false,
            front: None,
            applied: BTreeMap::new(),
            gamma_set: BTreeSet::new(),
            overlays: BTreeMap::new(),
            display_list,
            primary_before: None,
            running_apps: None,
            last_preset,
            pending_notice: None,
            changed,
            monitor_count: 0,
            outside_seen: BTreeMap::new(),
            sent: BTreeMap::new(),
            unsaved: false,
        }
    }

    fn fade_ms(&self) -> u32 {
        if self.settings.fade {
            self.settings.fade_ms
        } else {
            0
        }
    }

    fn monitors(&self) -> Vec<Monitor> {
        self.controller
            .snapshot()
            .into_iter()
            .map(|s| s.monitor)
            .collect()
    }

    /// Picks up monitors the controller found: their current brightness
    /// becomes the base, so starting DisplayForge changes nothing.
    pub fn sync_monitors(&mut self) {
        if !self.controller.ready() {
            return;
        }
        let snaps = self.controller.snapshot();
        // A value the window already shows (the demo's prepared state) wins
        // for screens without hardware control, whose level cannot be read.
        let shown: BTreeMap<MonitorKey, i32> = self
            .shared
            .live()
            .monitors
            .into_iter()
            .map(|m| (m.monitor.key, m.brightness))
            .collect();
        if snaps.len() != self.monitor_count {
            self.monitor_count = snaps.len();
            // Gamma ramps are reset by Windows when displays change.
            self.applied
                .retain(|k, _| snaps.iter().any(|s| &s.monitor.key == k));
        }
        for s in snaps {
            let key = s.monitor.key.clone();
            let level = s.levels.get(&Feature::Brightness).copied();
            let seen = self.outside_seen.insert(key.clone(), s.outside);
            if self.base.contains_key(&key) {
                // Not when a newer value of ours is still on its way.
                let current = s.handled == self.sent.get(&key).copied().unwrap_or(0);
                if current && seen.is_some_and(|n| n != s.outside) {
                    if let Some(l) = level {
                        self.changed_outside(&key, l.percent());
                    }
                }
                continue;
            }
            if s.monitor.supports(Feature::Brightness) && level.is_none() {
                // It has not told its brightness yet (still waking up). Guessing
                // would jump to full brightness; the controller asks again.
                continue;
            }
            let prefs = self.settings.prefs(&key);
            let base = match (s.monitor.supports(Feature::Brightness), level) {
                (true, Some(l)) => uncalibrate(l.percent(), prefs.min, prefs.max) as i32,
                _ => shown
                    .get(&key)
                    .copied()
                    .unwrap_or(100)
                    .clamp(self.settings.min_brightness(), 100),
            };
            self.base.insert(key.clone(), base);
            // Treat the current value as already sent: starting writes nothing.
            let hw = level.map(|_| calibrate(base.max(0) as u32, prefs.min, prefs.max));
            self.applied.insert(
                key,
                Applied {
                    hw,
                    ramp: None,
                    alpha: 0,
                },
            );
        }
    }

    /// Brightness was changed with the laptop's keys, the monitor's buttons
    /// or another program: go on from there instead of the old value.
    fn changed_outside(&mut self, key: &str, percent: u32) {
        let prefs = self.settings.prefs(key);
        let scheduled = self.settings.schedule.enabled && self.following && prefs.linked;
        let overlaid = self.idle
            || self
                .profile_applies(key)
                .is_some_and(|p| p.brightness.is_some());
        if scheduled || overlaid {
            // Something else decides what this screen shows.
            return;
        }
        let value = uncalibrate(percent, prefs.min, prefs.max) as i32;
        self.base.insert(key.to_string(), value);
        if let Some(a) = self.applied.get_mut(key) {
            // As if we had sent it, so nothing is written back.
            a.hw = Some(calibrate(value as u32, prefs.min, prefs.max));
        }
    }

    /// Forgets what was sent, so the next apply re-sends everything
    /// (after a display change or resume from sleep).
    pub fn invalidate(&mut self) {
        for a in self.applied.values_mut() {
            a.ramp = Some((0, 0));
        }
    }

    fn night(&self) -> (bool, u32) {
        if self.settings.schedule.enabled && self.following {
            if let Some(k) = self.sched_kelvin {
                return (k < KELVIN_NEUTRAL, k);
            }
        }
        (self.settings.night_light, self.settings.kelvin)
    }

    fn profile_applies(&self, key: &str) -> Option<&AppProfile> {
        let (_, p) = self.profile.as_ref()?;
        if p.only_its_monitor && self.profile_monitor.as_deref() != Some(key) {
            return None;
        }
        Some(p)
    }

    /// The brightness and colour temperature a monitor should have now.
    pub fn target(&self, key: &str) -> (i32, u32) {
        let base = self.base.get(key).copied().unwrap_or(100);
        let profile = self.profile_applies(key);
        let idle = self.idle.then_some(self.settings.idle.brightness);
        let value = profiles::effective_brightness(&Layers {
            base,
            profile: self.profile_brightness(key),
            idle,
        })
        .clamp(self.settings.min_brightness(), 100);
        let (night_on, kelvin) = self.night();
        let profile_kelvin = profile
            .and_then(|p| p.kelvin)
            .filter(|_| !self.over_profile.colour);
        let kelvin = profiles::effective_kelvin(night_on, kelvin, profile_kelvin);
        (value, kelvin)
    }

    /// The brightness an active profile asks for on this monitor, or what the
    /// user changed it to since the profile began.
    fn profile_brightness(&self, key: &str) -> Option<i32> {
        let wanted = self.profile_applies(key)?.brightness?;
        Some(
            self.over_profile
                .brightness
                .get(key)
                .copied()
                .unwrap_or(wanted)
                .clamp(self.settings.min_brightness(), 100),
        )
    }

    /// The brightness a slider shows and a step starts from: what the screen
    /// has now, leaving idle dimming aside.
    fn shown_brightness(&self, key: &str) -> i32 {
        self.profile_brightness(key)
            .unwrap_or_else(|| self.base.get(key).copied().unwrap_or(100))
    }

    /// A brightness chosen by hand: for the running profile's screens it
    /// lasts until the profile ends, for the others it is the new base.
    fn choose_brightness(&mut self, key: MonitorKey, value: i32) {
        if self.profile_brightness(&key).is_some() {
            self.over_profile.brightness.insert(key, value);
        } else {
            self.base.insert(key, value);
            self.manual_change();
        }
    }

    /// Sends whatever differs from what was last sent.
    pub fn apply(&mut self, fade_ms: u32) {
        for m in self.monitors() {
            let key = m.key.clone();
            let prefs = self.settings.prefs(&key);
            let (value, kelvin) = self.target(&key);
            let (hw, factor) = if m.supports(Feature::Brightness) {
                if !self.base.contains_key(&key) {
                    // Its own brightness is not known yet: leave it alone.
                    continue;
                }
                let (hw, f) = color::split_brightness(value);
                (Some(calibrate(hw, prefs.min, prefs.max)), f)
            } else {
                (None, software_factor(value))
            };
            let (ramp_factor, alpha) = match prefs.dim_method {
                DimMethod::Gamma => (factor, 0),
                DimMethod::Overlay => (1.0, color::overlay_alpha(factor)),
            };
            let ramp_id =
                if self.hardware_only || (kelvin >= KELVIN_NEUTRAL && ramp_factor >= 0.999) {
                    None
                } else {
                    Some((kelvin, (ramp_factor * 1000.0).round() as u32))
                };
            let last = self.applied.get(&key).copied().unwrap_or_default();
            if let Some(hw) = hw {
                if last.hw != Some(hw) {
                    *self.sent.entry(key.clone()).or_insert(0) += 1;
                    self.controller
                        .set_percent(&key, Feature::Brightness, hw, fade_ms);
                }
            }
            if last.ramp != ramp_id {
                match ramp_id {
                    None => {
                        if self.gamma_set.remove(&key) {
                            self.controller.set_gamma(&key, None);
                        }
                    }
                    Some((k, f)) => {
                        let ramp = color::ramp_safe(k, f as f32 / 1000.0);
                        self.controller.set_gamma(&key, Some(ramp));
                        self.gamma_set.insert(key.clone());
                    }
                }
            }
            if alpha > 0 {
                self.overlays.insert(key.clone(), alpha);
            } else {
                self.overlays.remove(&key);
            }
            self.applied.insert(
                key,
                Applied {
                    hw: hw.or(last.hw),
                    ramp: ramp_id,
                    alpha,
                },
            );
        }
        self.note_restore();
    }

    /// Notes what the screens should go back to if the session ended now.
    fn note_restore(&self) {
        let mut list: Restore = Vec::new();
        if self.idle || self.profile.is_some() {
            for (key, base) in &self.base {
                if self.applied.get(key).is_none_or(|a| a.hw.is_none()) {
                    continue;
                }
                if self.idle || self.profile_brightness(key).is_some() {
                    let prefs = self.settings.prefs(key);
                    let hw = calibrate((*base).max(0) as u32, prefs.min, prefs.max);
                    list.push((key.clone(), Feature::Brightness, hw));
                }
            }
            for (key, c) in &self.saved_contrast {
                list.push((key.clone(), Feature::Contrast, *c));
            }
        }
        if let Ok(mut r) = self.restore.lock() {
            *r = list;
        }
    }

    fn linked_keys(&self) -> Vec<MonitorKey> {
        self.monitors()
            .into_iter()
            .filter(|m| self.settings.prefs(&m.key).linked)
            .map(|m| m.key)
            .collect()
    }

    fn manual_change(&mut self) {
        if self.settings.schedule.enabled {
            self.following = false;
        }
    }

    fn save_settings(&mut self) {
        if let Ok(mut s) = self.shared.settings.lock() {
            s.night_light = self.settings.night_light;
            s.kelvin = self.settings.kelvin;
        }
        // Written at the next tick: dragging the colour slider sends many of these.
        self.unsaved = true;
    }

    fn write_settings(&mut self) {
        if !std::mem::take(&mut self.unsaved) || self.shared.demo {
            return;
        }
        if let Err(e) = self.shared.settings().save(&self.shared.dir) {
            self.pending_notice = Some(format!("The settings could not be saved: {e}"));
        }
    }

    pub fn apply_preset(&mut self, name: &str) -> bool {
        let Some(p) = self.settings.preset(name).cloned() else {
            self.pending_notice = Some(format!("There is no preset called \"{name}\"."));
            return false;
        };
        let min = self.settings.min_brightness();
        for m in self.monitors() {
            let v = p
                .per_monitor
                .get(&m.key)
                .copied()
                .unwrap_or(p.brightness)
                .clamp(min, 100);
            self.base.insert(m.key.clone(), v);
            if let Some(c) = p.contrast {
                if m.supports(Feature::Contrast) {
                    self.controller.set_percent(
                        &m.key,
                        Feature::Contrast,
                        c.min(100),
                        self.fade_ms(),
                    );
                }
            }
        }
        match p.kelvin {
            Some(k) => {
                self.settings.night_light = k < KELVIN_NEUTRAL;
                self.settings.kelvin = k.clamp(crate::settings::KELVIN_MIN, KELVIN_NEUTRAL);
            }
            None => self.settings.night_light = false,
        }
        // A preset picked while an app profile is active shows at once.
        if self.profile.is_some() {
            for m in self.monitors() {
                if self.profile_brightness(&m.key).is_some() {
                    if let Some(v) = self.base.get(&m.key).copied() {
                        self.over_profile.brightness.insert(m.key, v);
                    }
                }
            }
            self.over_profile.colour = true;
        }
        self.last_preset = Some(p.name.clone());
        self.manual_change();
        self.save_settings();
        self.apply(self.fade_ms().max(600));
        true
    }

    /// Handles one command. Returns false for `Quit`.
    pub fn handle(&mut self, cmd: Cmd) -> bool {
        self.sync_monitors();
        let min = self.settings.min_brightness();
        match cmd {
            Cmd::Brightness { key, value } => {
                let value = value.clamp(min, 100);
                let keys = match key {
                    Some(k) => vec![k],
                    None => self.linked_keys(),
                };
                for k in keys {
                    self.choose_brightness(k, value);
                }
                self.apply(self.fade_ms());
            }
            Cmd::Step(delta) => {
                for k in self.linked_keys() {
                    if !self.base.contains_key(&k) {
                        // Not known yet: a step from a guess would jump.
                        continue;
                    }
                    let v = self.shown_brightness(&k);
                    self.choose_brightness(k, (v + delta).clamp(min, 100));
                }
                self.apply(self.fade_ms().min(250));
            }
            Cmd::Feature {
                key,
                feature,
                value,
            } => {
                if feature == Feature::Brightness {
                    return self.handle(Cmd::Brightness {
                        key: Some(key),
                        value: value as i32,
                    });
                }
                if feature.continuous() {
                    self.controller
                        .set_percent(&key, feature, value.min(100), 0);
                } else {
                    self.controller.set_raw(&key, feature, value);
                }
            }
            Cmd::Preset(name) => {
                self.apply_preset(&name);
            }
            Cmd::NightLight(on) => {
                self.settings.night_light = on;
                self.over_profile.colour = self.profile.is_some();
                self.manual_change();
                self.save_settings();
                self.apply(0);
            }
            Cmd::Kelvin(k) => {
                self.settings.kelvin = k.clamp(crate::settings::KELVIN_MIN, KELVIN_NEUTRAL);
                self.settings.night_light = true;
                self.over_profile.colour = self.profile.is_some();
                self.manual_change();
                self.save_settings();
                self.apply(0);
            }
            Cmd::SettingsChanged => {
                let mut s = self.shared.settings();
                s.sanitize();
                self.settings = s;
                self.unsaved = true;
                self.write_settings();
                let min = self.settings.min_brightness();
                for v in self.base.values_mut() {
                    *v = (*v).clamp(min, 100);
                }
                // Calibration or dim method may have changed: send everything again.
                for a in self.applied.values_mut() {
                    a.hw = None;
                    a.ramp = Some((0, 0));
                }
                self.apply(0);
            }
            Cmd::Rescan => {
                self.controller.rescan();
                self.controller.refresh(Refresh::Everything);
                self.display_list = self.displays.displays();
            }
            Cmd::ApplyDisplay { device, change } => {
                let old_primary = self
                    .display_list
                    .iter()
                    .find(|d| d.primary)
                    .map(|d| d.device.clone());
                // "Make primary" sent for the display that already is primary is
                // the revert of an earlier change: the old primary gets it back.
                let target = match (&old_primary, &self.primary_before) {
                    (Some(p), Some(old))
                        if change.make_primary && *p == device && *old != device =>
                    {
                        old.clone()
                    }
                    _ => device.clone(),
                };
                let result = self
                    .displays
                    .apply(&target, &change)
                    .map_err(|e| e.to_string());
                if change.make_primary && result.is_ok() {
                    self.primary_before = if target == device { old_primary } else { None };
                }
                self.display_list = self.displays.displays();
                if let Ok(mut live) = self.shared.live.lock() {
                    live.display_result = Some((device, result));
                }
                self.controller.rescan();
            }
            Cmd::ReadAllVcp(key) => {
                let controller = self.controller.clone();
                let shared = self.shared.clone();
                std::thread::spawn(move || {
                    let values = controller.read_all(&key);
                    if let Ok(mut live) = shared.live.lock() {
                        live.vcp_dump = Some((key, values));
                    }
                    shared.wake();
                });
            }
            Cmd::ResumeSchedule => {
                self.following = true;
                self.last_point = None;
            }
            Cmd::ScreensOff => {
                // Done by the service on the real PC; nothing to simulate.
            }
            Cmd::Quit => return false,
        }
        self.publish();
        true
    }

    fn foreground_monitor(&self, front: &crate::foreground::Front) -> Option<MonitorKey> {
        let cx = front.rect.x + front.rect.w / 2;
        let cy = front.rect.y + front.rect.h / 2;
        self.monitors()
            .into_iter()
            .find(|m| m.rect.contains(cx, cy))
            .map(|m| m.key)
    }

    /// Converts a foreground window into the profile matcher's input.
    pub fn front_from(&self, front: Option<crate::foreground::Front>) -> Option<Foreground> {
        front.map(|f| Foreground {
            monitor: self.foreground_monitor(&f),
            exe: f.exe,
            fullscreen: f.fullscreen,
        })
    }

    /// Runs the schedule, profiles and idle dimming for this moment.
    pub fn tick(&mut self, inputs: &Inputs) {
        self.sync_monitors();
        self.write_settings();
        let mut fade = 1000;
        let tz = self.shared.tz.clone();

        // The schedule.
        let s = &self.settings;
        let resolved = if s.schedule.enabled {
            schedule::resolve(
                &s.schedule,
                &s.presets,
                s.location.as_ref(),
                inputs.now,
                tz.as_ref(),
            )
        } else {
            None
        };
        match &resolved {
            Some(r) => {
                let point = r.point.map(|p| (p, r.since));
                if point != self.last_point {
                    // A new point began: the schedule takes over again.
                    self.following = true;
                    self.last_point = point;
                }
                if self.following {
                    if let Some(b) = r.brightness {
                        let b = b.clamp(self.settings.min_brightness(), 100);
                        for k in self.linked_keys() {
                            self.base.insert(k, b);
                        }
                    }
                    self.sched_kelvin = r.kelvin;
                }
            }
            None => self.sched_kelvin = None,
        }
        self.sched_status = self.schedule_status(resolved.as_ref(), inputs.now);

        // Per-app profiles.
        self.front = inputs.front.clone();
        let picked = self
            .front
            .as_ref()
            .and_then(|f| profiles::pick(&self.settings.profiles, f))
            .map(|(i, p)| (i, p.clone()));
        // "Only the monitor the app is on" follows the app to another screen.
        let moved = picked.as_ref().is_some_and(|(_, p)| p.only_its_monitor)
            && self.front.as_ref().and_then(|f| f.monitor.clone()) != self.profile_monitor;
        if picked != self.profile || moved {
            self.switch_profile(picked);
            fade = 500;
        }

        // Idle dimming.
        let idle_cfg = &self.settings.idle;
        let fullscreen = self.front.as_ref().map(|f| f.fullscreen).unwrap_or(false);
        let want_idle = idle_cfg.enabled
            && inputs.idle_secs >= idle_cfg.after_minutes as u64 * 60
            && !(idle_cfg.skip_fullscreen && fullscreen);
        if want_idle != self.idle {
            self.idle = want_idle;
            fade = if want_idle { 2500 } else { 300 };
        }

        self.apply(fade);
        self.publish();
    }

    fn switch_profile(&mut self, picked: Option<(usize, AppProfile)>) {
        self.over_profile = OverProfile::default();
        // Restore the contrast the previous profile changed.
        let before = std::mem::take(&mut self.saved_contrast);
        for (key, c) in &before {
            self.controller.set_percent(key, Feature::Contrast, *c, 300);
        }
        self.profile_monitor = self.front.as_ref().and_then(|f| f.monitor.clone());
        self.profile = picked;
        if let Some((_, p)) = &self.profile {
            if let Some(c) = p.contrast {
                for s in self.controller.snapshot() {
                    let key = s.monitor.key.clone();
                    if !s.monitor.supports(Feature::Contrast) {
                        continue;
                    }
                    if p.only_its_monitor && self.profile_monitor.as_deref() != Some(&key) {
                        continue;
                    }
                    // Straight from one profile to the next: the level now on
                    // the monitor is still the previous profile's.
                    let own = before
                        .get(&key)
                        .copied()
                        .or_else(|| s.levels.get(&Feature::Contrast).map(|l| l.percent()));
                    if let Some(c) = own {
                        self.saved_contrast.insert(key.clone(), c);
                    }
                    self.controller
                        .set_percent(&key, Feature::Contrast, c.min(100), 300);
                }
            }
        }
    }

    fn schedule_status(&self, r: Option<&schedule::Resolved>, now: i64) -> ScheduleStatus {
        let s = &self.settings;
        let tz = self.shared.tz.clone();
        let mut status = ScheduleStatus {
            enabled: s.schedule.enabled,
            following: self.following,
            ..Default::default()
        };
        if let Some(loc) = &s.location {
            let day = timeutil::local_day(now, tz.as_ref());
            let sun = crate::solar::sun_times(day, loc.lat, loc.lon, tz.as_ref());
            status.sunrise = sun.sunrise;
            status.sunset = sun.sunset;
        }
        if let Some(r) = r {
            if let Some(p) = r.point.and_then(|i| s.schedule.points.get(i)) {
                status.current = Some(format!(
                    "Since {} ({})",
                    timeutil::fmt_hm(r.since, tz.as_ref()),
                    schedule::when_label(&p.when)
                ));
            }
            if let Some((i, t)) = r.next {
                if let Some(p) = s.schedule.points.get(i) {
                    status.next = Some((t, schedule::when_label(&p.when)));
                }
            }
        }
        status
    }

    /// The overall brightness shown in the tray tooltip: the first linked monitor's.
    pub fn headline_brightness(&self) -> Option<i32> {
        self.linked_keys()
            .first()
            .filter(|k| self.base.contains_key(*k))
            .map(|k| self.shown_brightness(k))
    }

    /// Writes the engine's part of the live state and wakes the window when it changed.
    pub fn publish(&mut self) {
        let snaps = self.controller.snapshot();
        let mut monitors: Vec<MonitorView> = snaps
            .into_iter()
            .map(|s| {
                let prefs = self.settings.prefs(&s.monitor.key);
                let brightness = self.shown_brightness(&s.monitor.key);
                MonitorView {
                    display_name: if prefs.rename.trim().is_empty() {
                        s.monitor.name.clone()
                    } else {
                        prefs.rename.trim().to_string()
                    },
                    levels: s.levels,
                    brightness,
                    fading: s.fading,
                    error: s.error,
                    monitor: s.monitor,
                }
            })
            .collect();
        monitors.sort_by_key(|m| m.monitor.number);
        let (night_on, kelvin) = self.night();
        let profile_kelvin = self
            .profile
            .as_ref()
            .and_then(|(_, p)| p.kelvin)
            .filter(|_| !self.over_profile.colour);
        let kelvin_now = profiles::effective_kelvin(night_on, kelvin, profile_kelvin);
        let ready = self.controller.ready();
        let changed = self.changed.swap(false, Ordering::SeqCst);
        let notice = self.pending_notice.take();
        let mut dirty = changed || notice.is_some();
        if let Ok(mut live) = self.shared.live.lock() {
            let before: LiveState = live.clone();
            live.ready = ready;
            live.monitors = monitors;
            live.displays = self.display_list.clone();
            live.night_on = kelvin_now < KELVIN_NEUTRAL;
            live.kelvin = kelvin_now;
            live.active_profile = self.profile.as_ref().map(|(_, p)| p.exe.clone());
            live.schedule = self.sched_status.clone();
            live.idle_dimmed = self.idle;
            if let Some(apps) = self.running_apps.take() {
                live.running_apps = apps;
            }
            live.last_preset = self.last_preset.clone();
            if notice.is_some() {
                live.notice = notice;
            }
            dirty |= *live != before;
        }
        if dirty {
            self.shared.wake();
        }
    }

    /// Undoes what is only temporary (idle dimming, an app profile), saves,
    /// and stops the controller, which restores every gamma ramp it changed.
    pub fn shutdown(mut self) {
        if self.idle || self.profile.is_some() {
            self.idle = false;
            self.switch_profile(None);
            self.apply(0);
        }
        self.write_settings();
        let Core { controller, .. } = self;
        match Arc::try_unwrap(controller) {
            Ok(c) => c.stop(),
            Err(arc) => {
                // A "read all" thread still holds it; it ends soon.
                for _ in 0..50 {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    if Arc::strong_count(&arc) == 1 {
                        break;
                    }
                }
                if let Ok(c) = Arc::try_unwrap(arc) {
                    c.stop();
                }
            }
        }
    }

    /// Monitors and what the engine would show for each (used by `--list`).
    pub fn connection_of(&self, key: &str) -> Option<Connection> {
        self.monitors()
            .into_iter()
            .find(|m| m.key == key)
            .map(|m| m.connection)
    }
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;
    use crate::demo;
    use crate::mock::{MockBackend, MockDisplays};
    use crate::settings::{Schedule, SchedulePoint, Trigger, When};
    use std::time::Duration;

    fn core_with(settings: Settings) -> (Core, MockBackend) {
        let mut shared = Shared::new(
            std::env::temp_dir().join("displayforge-policy-test"),
            settings,
            demo::tz(),
            true,
        );
        shared.fixed_now = Some(demo::now());
        let backend = demo::backend();
        let core = Core::new(
            Arc::new(shared),
            Box::new(backend.clone()),
            Box::new(MockDisplays::new(demo::displays())),
            Box::new(|| {}),
        );
        let start = std::time::Instant::now();
        while !core.controller.ready() && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        (core, backend)
    }

    fn settle(core: &Core) {
        assert!(core.controller.wait_idle(Duration::from_secs(5)));
    }

    #[test]
    fn starting_changes_nothing() {
        let (mut core, backend) = core_with(Settings::default());
        core.tick(&Inputs {
            now: demo::now(),
            ..Default::default()
        });
        settle(&core);
        assert!(
            backend.log().writes.is_empty(),
            "{:?}",
            backend.log().writes
        );
        assert!(backend.log().gamma.is_empty());
        assert_eq!(core.base[demo::KEY_MAIN], 55);
        core.shutdown();
    }

    #[test]
    fn manual_brightness_and_calibration() {
        let mut s = Settings::default();
        s.prefs_mut(demo::KEY_SIDE).min = 10;
        s.prefs_mut(demo::KEY_SIDE).max = 90;
        let (mut core, backend) = core_with(s);
        core.handle(Cmd::Brightness {
            key: None,
            value: 100,
        });
        settle(&core);
        assert_eq!(
            backend.value(demo::KEY_MAIN, Feature::Brightness),
            Some(100)
        );
        assert_eq!(backend.value(demo::KEY_SIDE, Feature::Brightness), Some(90));
        core.handle(Cmd::Brightness {
            key: Some(demo::KEY_LAPTOP.into()),
            value: 20,
        });
        settle(&core);
        assert_eq!(
            backend.value(demo::KEY_LAPTOP, Feature::Brightness),
            Some(20)
        );
        assert_eq!(
            backend.value(demo::KEY_MAIN, Feature::Brightness),
            Some(100)
        );
        core.shutdown();
    }

    #[test]
    fn below_zero_uses_gamma_and_is_restored() {
        let s = Settings {
            below_zero: true,
            ..Settings::default()
        };
        let (mut core, backend) = core_with(s);
        core.handle(Cmd::Brightness {
            key: Some(demo::KEY_MAIN.into()),
            value: -30,
        });
        settle(&core);
        assert_eq!(backend.value(demo::KEY_MAIN, Feature::Brightness), Some(0));
        assert!(backend.log().gamma.contains_key(demo::KEY_MAIN));
        core.handle(Cmd::Brightness {
            key: Some(demo::KEY_MAIN.into()),
            value: 40,
        });
        settle(&core);
        assert!(!backend.log().gamma.contains_key(demo::KEY_MAIN));
        // Night light, then shutting down restores every ramp.
        core.handle(Cmd::NightLight(true));
        settle(&core);
        assert!(backend.log().gamma.len() >= 3);
        core.shutdown();
        assert!(backend.log().gamma.is_empty());
    }

    #[test]
    fn presets_set_brightness_contrast_and_night_light() {
        let (mut core, backend) = core_with(Settings::default());
        assert!(core.apply_preset("night"));
        settle(&core);
        assert_eq!(backend.value(demo::KEY_MAIN, Feature::Brightness), Some(25));
        assert!(core.settings.night_light);
        assert_eq!(core.settings.kelvin, 3200);
        assert!(!core.apply_preset("nope"));
        core.shutdown();
    }

    #[test]
    fn profile_overrides_and_restores() {
        let mut s = Settings::default();
        s.profiles = vec![AppProfile {
            exe: "vlc.exe".into(),
            trigger: Trigger::Fullscreen,
            brightness: Some(100),
            contrast: Some(80),
            kelvin: Some(KELVIN_NEUTRAL),
            ..AppProfile::default()
        }];
        let (mut core, backend) = core_with(s);
        let vlc = |fullscreen| Inputs {
            now: demo::now(),
            front: Some(Foreground {
                exe: "vlc.exe".into(),
                fullscreen,
                monitor: Some(demo::KEY_MAIN.into()),
            }),
            idle_secs: 0,
        };
        core.tick(&vlc(false));
        settle(&core);
        assert!(core.profile.is_none());
        core.tick(&vlc(true));
        settle(&core);
        assert_eq!(
            backend.value(demo::KEY_MAIN, Feature::Brightness),
            Some(100)
        );
        assert_eq!(backend.value(demo::KEY_MAIN, Feature::Contrast), Some(80));
        core.tick(&Inputs {
            now: demo::now(),
            ..Default::default()
        });
        settle(&core);
        assert_eq!(backend.value(demo::KEY_MAIN, Feature::Brightness), Some(55));
        assert_eq!(backend.value(demo::KEY_MAIN, Feature::Contrast), Some(70));
        core.shutdown();
    }

    fn front(exe: &str, key: &str) -> Inputs {
        Inputs {
            now: demo::now(),
            front: Some(Foreground {
                exe: exe.into(),
                fullscreen: true,
                monitor: Some(key.into()),
            }),
            idle_secs: 0,
        }
    }

    fn nobody() -> Inputs {
        Inputs {
            now: demo::now(),
            ..Default::default()
        }
    }

    #[test]
    fn contrast_survives_going_from_one_profile_to_the_next() {
        let mut s = Settings::default();
        s.profiles = vec![
            AppProfile {
                exe: "vlc.exe".into(),
                contrast: Some(80),
                ..AppProfile::default()
            },
            AppProfile {
                exe: "game.exe".into(),
                contrast: Some(40),
                ..AppProfile::default()
            },
        ];
        let (mut core, backend) = core_with(s);
        for exe in ["vlc.exe", "game.exe"] {
            core.tick(&front(exe, demo::KEY_MAIN));
            settle(&core);
        }
        assert_eq!(backend.value(demo::KEY_MAIN, Feature::Contrast), Some(40));
        core.tick(&nobody());
        settle(&core);
        // The user's own contrast, not the first profile's.
        assert_eq!(backend.value(demo::KEY_MAIN, Feature::Contrast), Some(70));
        core.shutdown();
    }

    #[test]
    fn a_profile_for_one_monitor_follows_the_app() {
        let mut s = Settings::default();
        s.profiles = vec![AppProfile {
            exe: "vlc.exe".into(),
            brightness: Some(100),
            only_its_monitor: true,
            ..AppProfile::default()
        }];
        let (mut core, backend) = core_with(s);
        core.sync_monitors();
        let side = backend.value(demo::KEY_SIDE, Feature::Brightness);
        core.tick(&front("vlc.exe", demo::KEY_MAIN));
        settle(&core);
        assert_eq!(
            backend.value(demo::KEY_MAIN, Feature::Brightness),
            Some(100)
        );
        core.tick(&front("vlc.exe", demo::KEY_SIDE));
        settle(&core);
        assert_eq!(backend.value(demo::KEY_MAIN, Feature::Brightness), Some(55));
        assert_eq!(
            backend.value(demo::KEY_SIDE, Feature::Brightness),
            Some(100)
        );
        core.tick(&nobody());
        settle(&core);
        assert_eq!(backend.value(demo::KEY_SIDE, Feature::Brightness), side);
        core.shutdown();
    }

    #[test]
    fn keys_and_sliders_work_while_a_profile_is_active() {
        let mut s = Settings::default();
        s.profiles = vec![AppProfile {
            exe: "vlc.exe".into(),
            brightness: Some(100),
            ..AppProfile::default()
        }];
        let (mut core, backend) = core_with(s);
        core.tick(&front("vlc.exe", demo::KEY_MAIN));
        settle(&core);
        core.handle(Cmd::Step(-20));
        core.handle(Cmd::NightLight(true));
        settle(&core);
        assert_eq!(backend.value(demo::KEY_MAIN, Feature::Brightness), Some(80));
        assert!(backend.log().gamma.contains_key(demo::KEY_MAIN));
        let shown = core.shared.live();
        let main = shown
            .monitors
            .iter()
            .find(|m| m.monitor.key == demo::KEY_MAIN);
        assert_eq!(main.unwrap().brightness, 80);
        // It lasts while the app is in front, and only then.
        core.tick(&front("vlc.exe", demo::KEY_MAIN));
        settle(&core);
        assert_eq!(backend.value(demo::KEY_MAIN, Feature::Brightness), Some(80));
        core.tick(&nobody());
        settle(&core);
        assert_eq!(backend.value(demo::KEY_MAIN, Feature::Brightness), Some(55));
        core.shutdown();
    }

    #[test]
    fn leaving_puts_the_users_own_values_back() {
        let mut s = Settings::default();
        s.idle.enabled = true;
        s.idle.after_minutes = 1;
        s.idle.brightness = 5;
        s.profiles = vec![AppProfile {
            exe: "vlc.exe".into(),
            contrast: Some(80),
            ..AppProfile::default()
        }];
        s.idle.skip_fullscreen = false;
        let (mut core, backend) = core_with(s);
        let mut away = front("vlc.exe", demo::KEY_MAIN);
        away.idle_secs = 600;
        core.tick(&away);
        settle(&core);
        assert_eq!(backend.value(demo::KEY_MAIN, Feature::Brightness), Some(5));
        // What the service puts back when Windows shuts down.
        let restore = core.restore.lock().unwrap().clone();
        assert!(restore.contains(&(demo::KEY_MAIN.into(), Feature::Brightness, 55)));
        assert!(restore.contains(&(demo::KEY_MAIN.into(), Feature::Contrast, 70)));
        assert!(!restore.iter().any(|r| r.0 == demo::KEY_TV));
        core.shutdown();
        assert_eq!(backend.value(demo::KEY_MAIN, Feature::Brightness), Some(55));
        assert_eq!(backend.value(demo::KEY_MAIN, Feature::Contrast), Some(70));
    }

    #[test]
    fn goes_on_from_a_brightness_changed_elsewhere() {
        let (mut core, backend) = core_with(Settings::default());
        core.tick(&nobody());
        backend.put(demo::KEY_LAPTOP, Feature::Brightness, 20, 100);
        core.controller.refresh(Refresh::Poll);
        settle(&core);
        core.tick(&nobody());
        settle(&core);
        assert_eq!(core.base[demo::KEY_LAPTOP], 20);
        assert!(backend.log().writes.is_empty(), "nothing is written back");
        core.handle(Cmd::Step(10));
        settle(&core);
        assert_eq!(
            backend.value(demo::KEY_LAPTOP, Feature::Brightness),
            Some(30)
        );
        core.shutdown();
    }

    #[test]
    fn a_newer_value_of_ours_wins_over_a_change_elsewhere() {
        let (mut core, backend) = core_with(Settings::default());
        core.tick(&nobody());
        backend.put(demo::KEY_LAPTOP, Feature::Brightness, 20, 100);
        core.controller.refresh(Refresh::Poll);
        core.handle(Cmd::Brightness {
            key: Some(demo::KEY_LAPTOP.into()),
            value: 77,
        });
        settle(&core);
        core.tick(&nobody());
        settle(&core);
        assert_eq!(core.base[demo::KEY_LAPTOP], 77);
        assert_eq!(
            backend.value(demo::KEY_LAPTOP, Feature::Brightness),
            Some(77)
        );
        core.shutdown();
    }

    #[test]
    fn a_monitor_that_does_not_tell_its_brightness_is_left_alone() {
        // A monitor still waking up at sign-in: it lists brightness but does
        // not answer yet.
        let mut m = demo::monitors().remove(1);
        m.features = vec![Feature::Brightness];
        let backend = MockBackend::new(vec![m]);
        backend.forget(demo::KEY_MAIN, Feature::Brightness);
        let mut core = Core::new(
            Arc::new(Shared::new(
                std::env::temp_dir(),
                Settings::default(),
                demo::tz(),
                true,
            )),
            Box::new(backend.clone()),
            Box::new(MockDisplays::new(demo::displays())),
            Box::new(|| {}),
        );
        settle(&core);
        core.tick(&nobody());
        settle(&core);
        core.handle(Cmd::Step(10));
        settle(&core);
        assert!(
            backend.log().writes.is_empty(),
            "{:?}",
            backend.log().writes
        );
        // It answers now: its own value is the starting point.
        backend.put(demo::KEY_MAIN, Feature::Brightness, 35, 100);
        core.controller.refresh(Refresh::Poll);
        settle(&core);
        core.tick(&nobody());
        settle(&core);
        assert_eq!(core.base[demo::KEY_MAIN], 35);
        assert!(backend.log().writes.is_empty());
        core.shutdown();
    }

    #[test]
    fn idle_dims_and_wakes() {
        let mut s = Settings::default();
        s.idle.enabled = true;
        s.idle.after_minutes = 2;
        s.idle.brightness = 10;
        let (mut core, backend) = core_with(s);
        core.tick(&Inputs {
            now: demo::now(),
            front: None,
            idle_secs: 200,
        });
        settle(&core);
        assert_eq!(backend.value(demo::KEY_MAIN, Feature::Brightness), Some(10));
        core.tick(&Inputs {
            now: demo::now(),
            front: None,
            idle_secs: 1,
        });
        settle(&core);
        assert_eq!(backend.value(demo::KEY_MAIN, Feature::Brightness), Some(55));
        core.shutdown();
    }

    #[test]
    fn schedule_follows_until_manual_change() {
        let mut s = Settings::default();
        s.schedule = Schedule {
            enabled: true,
            points: vec![
                SchedulePoint {
                    when: When::Time { minutes: 8 * 60 },
                    brightness: Some(90),
                    kelvin: Some(KELVIN_NEUTRAL),
                    preset: None,
                },
                SchedulePoint {
                    when: When::Time { minutes: 19 * 60 },
                    brightness: Some(40),
                    kelvin: Some(4000),
                    preset: None,
                },
            ],
            transition_minutes: 0,
        };
        let (mut core, backend) = core_with(s);
        let at = |h: i64, m: i64| Inputs {
            now: demo::now() - (19 * 60 + 40) * 60 + (h * 60 + m) * 60,
            ..Default::default()
        };
        core.tick(&at(19, 40));
        settle(&core);
        assert_eq!(backend.value(demo::KEY_MAIN, Feature::Brightness), Some(40));
        assert!(backend.log().gamma.contains_key(demo::KEY_MAIN));
        core.handle(Cmd::Brightness {
            key: None,
            value: 70,
        });
        core.tick(&at(19, 45));
        settle(&core);
        assert!(!core.following);
        assert_eq!(backend.value(demo::KEY_MAIN, Feature::Brightness), Some(70));
        core.handle(Cmd::ResumeSchedule);
        core.tick(&at(19, 50));
        settle(&core);
        assert_eq!(backend.value(demo::KEY_MAIN, Feature::Brightness), Some(40));
        core.shutdown();
    }

    #[test]
    fn display_change_reports_what_to_revert_to() {
        let (mut core, _) = core_with(Settings::default());
        let d = demo::displays()[1].clone();
        let mode = d.modes.iter().find(|m| m.width < d.current.width).copied();
        core.handle(Cmd::ApplyDisplay {
            device: d.device.clone(),
            change: crate::model::DisplayChange {
                mode,
                ..Default::default()
            },
        });
        let result = core.shared.live().display_result.unwrap();
        assert_eq!(result.1.unwrap().mode, Some(d.current));
        core.shutdown();
    }

    #[test]
    fn making_primary_is_reverted_to_the_old_primary() {
        let (mut core, _) = core_with(Settings::default());
        let laptop = demo::displays()[0].device.clone();
        let main = demo::displays()[1].device.clone();
        let make = crate::model::DisplayChange {
            make_primary: true,
            ..Default::default()
        };
        core.handle(Cmd::ApplyDisplay {
            device: laptop.clone(),
            change: make.clone(),
        });
        let (device, before) = core.shared.live().display_result.unwrap();
        assert_eq!(device, laptop);
        let before = before.unwrap();
        assert!(before.make_primary);
        let primary = |core: &Core| {
            core.shared
                .live()
                .displays
                .iter()
                .find(|d| d.primary)
                .map(|d| d.device.clone())
        };
        core.publish();
        assert_eq!(primary(&core), Some(laptop.clone()));
        // The window sends the "before" change for the same device.
        core.handle(Cmd::ApplyDisplay {
            device: laptop,
            change: before,
        });
        core.publish();
        assert_eq!(primary(&core), Some(main));
        core.shutdown();
    }

    #[test]
    fn software_only_factor_range() {
        assert!((software_factor(100) - 1.0).abs() < 1e-6);
        assert!((software_factor(MIN_BELOW_ZERO) - 0.25).abs() < 1e-6);
        assert!(software_factor(50) < software_factor(60));
    }
}
