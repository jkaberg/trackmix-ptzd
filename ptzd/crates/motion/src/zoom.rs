//! Tele digital zoom (plan §2.3, §6). `device` crops the tele stream before
//! encoding. Levels are hybrid magnification x1000 relative to the wide lens
//! (measured 2026-11-29): 1000 = the whole wide view, up to `tele_level` a
//! crop of the wide sensor, from there the tele sensor, cropped up to 6000.
//!
//! Live changes go straight to the encoder (fast, no flash write). `device`'s
//! own PTZ level is polled to adopt changes made in the Reolink app, and is
//! synced to ptzd's level once it has been steady, so `device` restores the
//! same view at boot.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use ptzd_core::{PtzError, ZoomDev};

use crate::clock::Clock;
use crate::config::Fov;

/// `device` clamps to this range (bc_ptz.cpp 0x60f44).
pub const LEVEL_MIN: u32 = 1000;
pub const LEVEL_MAX: u32 = 6000;

#[derive(Clone, Debug)]
pub struct ZoomConfig {
    /// Lowest level that shows the tele sensor; `tele_fov` is measured there.
    /// Measured 2026-11-29: 2667 is still the wide crop, 2700 the tele view.
    pub tele_level: u32,
    /// MOVING after a change. `device` animates the crop over 0.27-0.84 s
    /// (measured), plus the 0.40 s settle used for pan/tilt.
    pub settle: Duration,
    /// Reads of `device`'s PTZ level, to adopt app changes.
    pub poll: Duration,
    /// Write ptzd's level to `device`'s PTZ state after it has been steady
    /// this long (zero = never).
    pub sync_after: Duration,
    /// ContinuousMove: generic units per second at velocity 1.
    pub speed: f64,
    /// Worker cadence while zooming continuously.
    pub tick: Duration,
}

impl Default for ZoomConfig {
    fn default() -> Self {
        ZoomConfig {
            tele_level: 2700,
            settle: Duration::from_millis(1250),
            poll: Duration::from_secs(5),
            sync_after: Duration::from_secs(10),
            speed: 0.4,
            tick: Duration::from_millis(100),
        }
    }
}

impl ZoomConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !(LEVEL_MIN < self.tele_level && self.tele_level < LEVEL_MAX) {
            return Err(format!("zoom_tele_level must be within {LEVEL_MIN}..{LEVEL_MAX}"));
        }
        if !(self.speed.is_finite() && self.speed > 0.0) {
            return Err("zoom_speed must be > 0".into());
        }
        if self.tick.is_zero() || self.poll.is_zero() {
            return Err("zoom tick and poll must be > 0".into());
        }
        Ok(())
    }
}

/// Generic 0..1 <-> level, logarithmic: each 0.1 is the same magnification
/// step (about 1.2x), so Frigate's relative zoom acts alike at both ends.
pub fn level_of(z: f64) -> u32 {
    let z = if z.is_finite() { z.clamp(0.0, 1.0) } else { 0.0 };
    let r = LEVEL_MAX as f64 / LEVEL_MIN as f64;
    ((LEVEL_MIN as f64 * r.powf(z)).round() as u32).clamp(LEVEL_MIN, LEVEL_MAX)
}

pub fn generic_of(level: u32) -> f64 {
    let l = level.clamp(LEVEL_MIN, LEVEL_MAX) as f64;
    (l / LEVEL_MIN as f64).ln() / (LEVEL_MAX as f64 / LEVEL_MIN as f64).ln()
}

/// Field of view of the tele stream at `level`. The FOVs are the measured
/// image scale at the centre, so a crop by k divides them by k.
pub fn fov_at(level: u32, wide: Fov, tele: Fov, tele_level: u32) -> Fov {
    let l = level.clamp(LEVEL_MIN, LEVEL_MAX) as f64;
    let (base, k) = if level < tele_level { (wide, l / LEVEL_MIN as f64) } else { (tele, l / tele_level as f64) };
    Fov { h: base.h / k, v: base.v / k }
}

struct St {
    /// What ptzd last applied (or adopted). None until `device` was read.
    level: Option<u32>,
    changed_at: Duration,
    /// Generic velocity and its deadline.
    cont: Option<(f64, Duration)>,
    cont_z: f64,
    last_tick: Duration,
    /// `device`'s PTZ level as last read or written.
    ptz_known: Option<u32>,
    next_poll: Duration,
}

pub struct Zoom {
    dev: Arc<dyn ZoomDev>,
    clock: Arc<dyn Clock>,
    cfg: ZoomConfig,
    st: Mutex<St>,
    stop: AtomicBool,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl Zoom {
    pub fn new(dev: Arc<dyn ZoomDev>, clock: Arc<dyn Clock>, cfg: ZoomConfig) -> Arc<Zoom> {
        let now = clock.now();
        Arc::new(Zoom {
            dev,
            clock,
            cfg,
            st: Mutex::new(St {
                level: None,
                changed_at: now,
                cont: None,
                cont_z: 0.0,
                last_tick: now,
                ptz_known: None,
                next_poll: now,
            }),
            stop: AtomicBool::new(false),
            handle: Mutex::new(None),
        })
    }

    /// Worker: continuous zoom, polling and sync.
    pub fn spawn(self: &Arc<Self>) {
        let z = self.clone();
        let h = std::thread::spawn(move || {
            while !z.stop.load(Ordering::SeqCst) {
                z.tick();
                z.clock.sleep(z.cfg.tick);
            }
        });
        *self.handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(h);
    }

    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = h.join();
        }
    }

    fn lock(&self) -> MutexGuard<'_, St> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn level(&self) -> Option<u32> {
        self.lock().level
    }

    pub fn generic(&self) -> Option<f32> {
        self.level().map(|l| generic_of(l) as f32)
    }

    pub fn moving(&self) -> bool {
        let s = self.lock();
        s.cont.is_some() || self.clock.now() < s.changed_at + self.cfg.settle
    }

    /// Tele FOV now; tele's 1x FOV until the level is known.
    pub fn fov(&self, wide: Fov, tele: Fov) -> Fov {
        let l = self.level().unwrap_or(self.cfg.tele_level);
        fov_at(l, wide, tele, self.cfg.tele_level)
    }

    fn apply(&self, s: &mut St, level: u32) -> Result<(), PtzError> {
        let level = level.clamp(LEVEL_MIN, LEVEL_MAX);
        if s.level == Some(level) {
            return Ok(());
        }
        self.dev.set_enc(level)?;
        log::debug!("zoom {:?} -> {level}", s.level);
        s.level = Some(level);
        s.changed_at = self.clock.now();
        Ok(())
    }

    fn ready(&self, s: &St) -> Result<u32, PtzError> {
        s.level.ok_or_else(|| PtzError::NotReady("zoom level not read from device yet".into()))
    }

    pub fn set_level(&self, level: u32) -> Result<(), PtzError> {
        let mut s = self.lock();
        self.ready(&s)?;
        s.cont = None;
        self.apply(&mut s, level)
    }

    pub fn absolute(&self, z: f32) -> Result<(), PtzError> {
        unit("zoom", z, 0.0)?;
        self.set_level(level_of(z as f64))
    }

    pub fn relative(&self, dz: f32) -> Result<(), PtzError> {
        unit("zoom", dz, -1.0)?;
        let mut s = self.lock();
        let cur = self.ready(&s)?;
        s.cont = None;
        self.apply(&mut s, level_of(generic_of(cur) + dz as f64))
    }

    pub fn continuous(&self, v: f32, timeout: Option<Duration>, max: Duration) -> Result<(), PtzError> {
        unit("zoom velocity", v, -1.0)?;
        let mut s = self.lock();
        let cur = self.ready(&s)?;
        if v.abs() < 1e-3 {
            drop(s);
            self.stop_continuous();
            return Ok(());
        }
        let now = self.clock.now();
        s.cont = Some((v as f64 * self.cfg.speed, now + timeout.unwrap_or(max).min(max)));
        s.cont_z = generic_of(cur);
        s.last_tick = now;
        Ok(())
    }

    pub fn stop_continuous(&self) {
        let mut s = self.lock();
        if s.cont.take().is_some() {
            s.changed_at = self.clock.now();
        }
    }

    /// One worker step (tests call it directly).
    pub fn tick(&self) {
        let now = self.clock.now();
        let mut s = self.lock();
        if s.level.is_none() {
            if now < s.next_poll {
                return;
            }
            s.next_poll = now + self.cfg.poll;
            drop(s);
            // First contact: adopt `device`'s level and push it to the
            // encoder, which may hold a level from an earlier ptzd run.
            match self.dev.ptz_level() {
                Ok(l) => {
                    let mut s = self.lock();
                    if let Err(e) = self.dev.set_enc(l) {
                        log::warn!("zoom: set {l} failed: {e}");
                        return;
                    }
                    log::info!("zoom: device level {l}");
                    s.level = Some(l);
                    s.ptz_known = Some(l);
                    s.changed_at = now;
                }
                Err(e) => log::warn!("zoom: reading device level failed: {e}"),
            }
            return;
        }
        if let Some((rate, deadline)) = s.cont {
            let dt = now.saturating_sub(s.last_tick).as_secs_f64();
            s.last_tick = now;
            let z = (s.cont_z + rate * dt).clamp(0.0, 1.0);
            s.cont_z = z;
            if let Err(e) = self.apply(&mut s, level_of(z)) {
                log::warn!("zoom: continuous step failed: {e:?}");
                s.cont = None;
            } else if now >= deadline || z <= 0.0 || z >= 1.0 {
                s.cont = None;
                s.changed_at = now;
            }
            return;
        }
        let steady = now >= s.changed_at + self.cfg.settle;
        if !steady || now < s.next_poll {
            return;
        }
        s.next_poll = now + self.cfg.poll;
        let (known, mine, since) = (s.ptz_known, s.level, s.changed_at);
        drop(s);
        let p = match self.dev.ptz_level() {
            Ok(p) => p,
            Err(e) => {
                log::warn!("zoom: reading device level failed: {e}");
                return;
            }
        };
        let mut s = self.lock();
        if s.changed_at != since || s.cont.is_some() {
            return; // ptzd zoomed meanwhile; next poll
        }
        if known != Some(p) {
            // Someone else (the Reolink app, a Reolink preset) zoomed.
            log::info!("zoom: device level changed to {p}, adopting it");
            s.ptz_known = Some(p);
            s.level = Some(p);
            s.changed_at = now;
            return;
        }
        let sync = !self.cfg.sync_after.is_zero() && now >= since + self.cfg.sync_after;
        if let (true, Some(l)) = (sync, mine) {
            if Some(l) != known {
                drop(s);
                match self.dev.set_ptz(l) {
                    Ok(()) => {
                        log::debug!("zoom: device level synced to {l}");
                        let mut s = self.lock();
                        s.ptz_known = Some(l);
                        // A zoom accepted during the write was overridden by
                        // `device` re-posting `l` to the encoder: send it again.
                        if let Some(cur) = s.level.filter(|c| *c != l) {
                            if let Err(e) = self.dev.set_enc(cur) {
                                log::warn!("zoom: re-applying {cur} failed: {e}");
                            }
                        }
                    }
                    Err(e) => log::warn!("zoom: device sync to {l} failed: {e}"),
                }
            }
        }
    }
}

fn unit(name: &str, v: f32, lo: f32) -> Result<(), PtzError> {
    if v.is_finite() && (lo..=1.0).contains(&v) {
        Ok(())
    } else {
        Err(PtzError::InvalidArg(format!("{name}={v} outside {lo}..1")))
    }
}
