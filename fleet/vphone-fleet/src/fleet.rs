//! Running phones: start and stop through `tools/phone-up.sh`, health, auto-restart, and the
//! parking loop (ACTIVE, IDLE, PARKED; docs/DENSITY.md "Parking and memory").
//!
//! A phone is managed while `runs/<id>/pid` exists; a vphone-fleet that restarts adopts every
//! phone it finds that way, so the phones never depend on this process staying up.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use vphone_api_proxy::{Upstream, log};

use crate::api::lock;
use crate::config::{Config, Feature, Paths, Source, Switch, Tunables};
use crate::host;
use crate::journal::Journal;
use crate::phone::{self, PhoneToml};

pub(crate) use launch::{AfterWake, stop_phone};
use launch::{is_phone, launch, pid_alive, read_pid};

/// How often a running phone's `/v1/health` is checked. Each check is a request iOS answers, so
/// once a second for every phone would cost CPU on a host that is already CPU-bound.
pub(crate) const HEALTH_EVERY: u64 = 10;
/// Seconds a phone must have run before its death restarts it at once: a phone that dies while
/// booting is restarted at most this often.
const RESTART_BACKOFF: u64 = 60;
/// CPU weights: systemd's default for every phone, ten times that for the phone in use.
const WEIGHT_IDLE: &str = "100";
const WEIGHT_ACTIVE: &str = "1000";

/// Seconds on a monotonic clock that starts with this process.
pub(crate) fn monotonic() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Power {
    /// Used within `idle_secs`: high CPU weight, the fast cores.
    Active,
    /// Running at normal weight on every core.
    Idle,
    /// Paused with QMP `stop`: no CPU; its memory may be reclaimed.
    Parked,
}

impl Power {
    fn name(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Idle => "idle",
            Self::Parked => "parked",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParkStage {
    Awake,
    Parked { since: u64 },
    DeepParked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Writeback {
    Off,
    On,
}

fn set_zswap_writeback(cg: &Path, mode: Writeback) {
    let val = match mode {
        Writeback::Off => "0",
        Writeback::On => "1",
    };
    if let Err(e) = fs::write(cg.join("memory.zswap.writeback"), val)
        && !matches!(
            e.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
        )
    {
        log!(
            "[fleet] writing {val} to {}/memory.zswap.writeback: {e}",
            cg.display()
        );
    }
}

struct ReclaimJob {
    id: String,
    cgroup: PathBuf,
    amount: String,
    writeback: Option<Writeback>,
    power_gen: Arc<AtomicU64>,
    expected_gen: u64,
    label: &'static str,
}

fn spawn_reclaim(job: ReclaimJob) {
    // memory.reclaim blocks while it reclaims: never under the fleet's lock.
    thread::spawn(move || {
        if job.power_gen.load(Ordering::Acquire) != job.expected_gen {
            return;
        }
        if let Some(wb) = job.writeback {
            set_zswap_writeback(&job.cgroup, wb);
        }
        if job.power_gen.load(Ordering::Acquire) != job.expected_gen {
            return;
        }
        // EAGAIN means less than asked could be reclaimed (the rest stays resident), so
        // the outcome is what is left, not the error.
        let result = host::cgroup_write(&job.cgroup, "memory.reclaim", &job.amount)
            .map_or_else(|e| e, |()| format!("reclaimed {}", job.amount));
        let left = fs::read_to_string(job.cgroup.join("memory.current")).unwrap_or_default();
        log!(
            "[fleet] {} {}: {result}; {} MiB resident",
            job.id,
            job.label,
            left.trim().parse::<u64>().unwrap_or(0) >> 20
        );
    });
}

#[derive(Debug)]
struct Running {
    pid: i32,
    /// Set when this process started it: kept to reap it.
    child: Option<Child>,
    cid: u32,
    cgroup: Option<PathBuf>,
    power: Power,
    park_stage: ParkStage,
    /// Incremented on every park/wake so background reclaim threads abort if the phone wakes.
    power_gen: Arc<AtomicU64>,
    last_used: u64,
    started: u64,
    last_ok: u64,
    last_check: u64,
    healthy: Option<bool>,
    /// The proxy's `runs/<id>/activity` time when last seen; a change is a use.
    activity: Option<SystemTime>,
    /// Its exit is recorded: recorded once, not at every tick until it restarts.
    exit_recorded: bool,
    /// Its failing health is recorded, once until it answers again.
    unhealthy_recorded: bool,
}

impl Running {
    /// Started, has not answered /v1/health yet (`last_ok` starts at `started`), and is inside
    /// `boot_secs`: parking it now would freeze the guest before vphoned is up.
    fn booting(&self, now: u64, boot_secs: u64) -> bool {
        self.last_ok <= self.started && now < self.started + boot_secs
    }
}

/// Every phone this process manages, and how it treats them.
#[derive(Debug)]
pub(crate) struct Fleet {
    pub(crate) paths: Paths,
    pub(crate) config: Config,
    /// Injected in tests; [`monotonic`] otherwise.
    pub(crate) clock: fn() -> u64,
    pub(crate) cgroup_root: PathBuf,
    pub(crate) vsock_dir: PathBuf,
    /// The cores an active phone gets (empty: no pinning), and all of them.
    pub(crate) fast: Vec<usize>,
    pub(crate) all: Vec<usize>,
    /// Starts, stops, parks, wakes and failures, for `/diag` and `/events`.
    pub(crate) journal: Journal,
    phones: BTreeMap<String, Running>,
}

impl Fleet {
    pub(crate) fn new(paths: Paths, config: Config) -> Self {
        let all = fs::read_to_string("/sys/devices/system/cpu/online")
            .ok()
            .and_then(|s| host::parse_cpus(&s).ok())
            .unwrap_or_default();
        Self {
            paths,
            config,
            clock: monotonic,
            cgroup_root: PathBuf::from("/sys/fs/cgroup"),
            vsock_dir: std::env::var_os("VSOCK_DIR")
                .map_or_else(|| PathBuf::from("/tmp/vphone-vsock"), PathBuf::from),
            fast: Vec::new(),
            all,
            journal: Journal::default(),
            phones: BTreeMap::new(),
        }
    }

    fn on(&self, f: Feature) -> bool {
        self.config.features.on(f)
    }

    fn upstream(&self, cid: u32) -> Upstream {
        Upstream::new(cid, &self.vsock_dir)
    }

    pub(crate) fn upstream_of(&self, id: &str) -> Option<Upstream> {
        self.phones.get(id).map(|p| self.upstream(p.cid))
    }

    fn track(&mut self, id: &str, pid: i32, child: Option<Child>, cid: u32, power: Power) {
        let now = (self.clock)();
        let park_stage = if power == Power::Parked {
            ParkStage::Parked { since: now }
        } else {
            ParkStage::Awake
        };
        self.phones.insert(
            id.to_owned(),
            Running {
                pid,
                child,
                cid,
                cgroup: None,
                power,
                park_stage,
                power_gen: Arc::new(AtomicU64::new(0)),
                last_used: now,
                started: now,
                last_ok: now,
                last_check: 0,
                healthy: None,
                activity: None,
                exit_recorded: false,
                unhealthy_recorded: false,
            },
        );
    }

    /// Starts phone `id` unless it already runs.
    pub(crate) fn start(&mut self, id: &str) -> Result<String, String> {
        let tracked = self.phones.get_mut(id).map(|p| (Self::alive(p), p.pid));
        if let Some((true, pid)) = tracked {
            return Ok(format!("phone {id} already runs (pid {pid})"));
        }
        // Started elsewhere (`vphone-fleet start` in another process) since this one last looked:
        // adopt it rather than launch a second QEMU and orphan the first. shortcut: a launcher
        // caught mid-execve (empty cmdline, microseconds) is not recognised; phone-up.sh's locks
        // still refuse the second QEMU, at the cost of its pid file. Retry next tick if seen.
        if let Some(pid) = read_pid(&self.paths.run(id))
            && tracked.map(|(_, p)| p) != Some(pid)
            && pid_alive(pid)
            && is_phone(pid, id)
        {
            self.forget(id);
            self.adopt();
            return Ok(format!("phone {id} already runs (pid {pid}, adopted)"));
        }
        let (child, cid) = launch(&self.paths, &self.vsock_dir, id)
            .inspect_err(|e| self.journal.record(id, "phone.start_failed", e))?;
        let pid = i32::try_from(child.id()).map_err(|e| e.to_string())?;
        self.track(id, pid, Some(child), cid, Power::Active);
        self.journal
            .record(id, "phone.started", &format!("pid {pid}"));
        Ok(format!("phone {id} started (pid {pid})"))
    }

    /// Stops managing `id`; the caller then stops it with [`stop_phone`], outside the lock.
    pub(crate) fn forget(&mut self, id: &str) -> Option<Child> {
        self.phones.remove(id).and_then(|p| p.child)
    }

    fn alive(p: &mut Running) -> bool {
        match &mut p.child {
            Some(c) => matches!(c.try_wait(), Ok(None)),
            None => pid_alive(p.pid),
        }
    }

    /// Unmanaged live `runs/<id>/pid` entries ready to be queried over QMP outside the lock.
    fn adopt_candidates(&self) -> Vec<(String, i32, u32, PathBuf)> {
        let Ok(runs) = fs::read_dir(&self.paths.runs) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in runs.flatten() {
            let id = entry.file_name().to_string_lossy().into_owned();
            if self.phones.contains_key(&id) || phone::check_name("phone id", &id).is_err() {
                continue;
            }
            let Some(pid) = read_pid(&entry.path()) else {
                continue;
            };
            let Ok(toml) = PhoneToml::read(&self.paths.phone(&id)) else {
                continue;
            };
            if !pid_alive(pid) || !is_phone(pid, &id) {
                continue;
            }
            out.push((id, pid, toml.cid, entry.path().join("qmp.sock")));
        }
        out
    }

    fn finish_adopt(&mut self, adopted: Vec<(String, i32, u32, Power)>) {
        for (id, pid, cid, power) in adopted {
            if !self.phones.contains_key(&id) {
                self.track(&id, pid, None, cid, power);
            }
        }
    }

    /// Adopts every phone with a live `runs/<id>/pid` that is not managed yet; a paused one comes
    /// back parked.
    pub(crate) fn adopt(&mut self) {
        let adopted = self
            .adopt_candidates()
            .into_iter()
            .map(|(id, pid, cid, sock)| {
                let paused =
                    host::qmp(&sock, "query-status").is_ok_and(|s| s.contains("\"paused\""));
                let power = if paused { Power::Parked } else { Power::Idle };
                (id, pid, cid, power)
            })
            .collect();
        self.finish_adopt(adopted);
    }

    fn apply_weight(&self, p: &Running) {
        if !self.on(Feature::CpuPriority) {
            return;
        }
        if let Some(cg) = &p.cgroup {
            let w = if p.power == Power::Active {
                WEIGHT_ACTIVE
            } else {
                WEIGHT_IDLE
            };
            if let Err(e) = host::cgroup_write(cg, "cpu.weight", w) {
                log!("[fleet] {e}");
            }
        }
    }

    fn apply_cpus(&self, p: &Running) {
        if !self.on(Feature::CorePinning) || self.fast.is_empty() {
            return;
        }
        let cpus = if p.power == Power::Active {
            &self.fast
        } else {
            &self.all
        };
        if let Err(e) = host::pin(p.cgroup.as_deref(), p.pid, cpus) {
            log!("[fleet] pid {}: {e}", p.pid);
        }
    }

    fn set_power(&mut self, id: &str, power: Power) {
        if let Some(p) = self.phones.get_mut(id) {
            p.power = power;
        }
        if let Some(p) = self.phones.get(id) {
            self.apply_weight(p);
            self.apply_cpus(p);
        }
    }

    fn prepare_park(&self, id: &str) -> Result<Option<(PathBuf, u64)>, String> {
        let p = self
            .phones
            .get(id)
            .ok_or(format!("phone {id} is not running"))?;
        if p.power == Power::Parked {
            return Ok(None);
        }
        Ok(Some((self.paths.run(id).join("qmp.sock"), p.last_used)))
    }

    fn finish_park(&mut self, id: &str, snapshot_last_used: u64) -> ParkOutcome {
        let now = (self.clock)();
        let Some(p) = self.phones.get_mut(id) else {
            return ParkOutcome::Gone;
        };
        if p.last_used > snapshot_last_used {
            return ParkOutcome::UsedWhileParking(self.paths.run(id).join("qmp.sock"));
        }
        let expected_gen = p.power_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let power_gen = Arc::clone(&p.power_gen);
        let cgroup = p.cgroup.clone();
        p.park_stage = ParkStage::Parked { since: now };
        self.set_power(id, Power::Parked);
        if self.on(Feature::MemoryReclaim)
            && let Some(cgroup) = cgroup
        {
            let writeback = (self.config.tunables.deep_park_secs > 0).then_some(Writeback::Off);
            spawn_reclaim(ReclaimJob {
                id: id.to_owned(),
                cgroup,
                amount: self.config.tunables.reclaim_on_park.clone(),
                writeback,
                power_gen,
                expected_gen,
                label: "parked",
            });
        }
        self.journal
            .record(id, "phone.parked", "idle, or past max_awake");
        ParkOutcome::Parked(format!("phone {id} parked"))
    }

    /// Pauses phone `id` (QMP `stop`) and, with `memory_reclaim`, reclaims its memory.
    #[cfg(test)]
    pub(crate) fn park(&mut self, id: &str) -> Result<String, String> {
        let Some((qmp, last_used)) = self.prepare_park(id)? else {
            return Ok(format!("phone {id} is already parked"));
        };
        host::qmp(&qmp, "stop").inspect_err(|e| self.journal.record(id, "phone.park_failed", e))?;
        match self.finish_park(id, last_used) {
            ParkOutcome::Parked(m) => Ok(m),
            ParkOutcome::UsedWhileParking(sock) => {
                let _ = host::qmp(&sock, "cont");
                Ok(format!("phone {id} used while parking; kept awake"))
            }
            ParkOutcome::Gone => Err(format!("phone {id} is not running")),
        }
    }

    fn prepare_wake(&mut self, id: &str) -> Result<Option<WakePlan>, String> {
        let now = (self.clock)();
        let memory_reclaim = self.on(Feature::MemoryReclaim);
        let qmp = self.paths.run(id).join("qmp.sock");
        let p = self
            .phones
            .get_mut(id)
            .ok_or(format!("phone {id} is not running"))?;
        p.last_used = now;
        if p.power != Power::Parked {
            if p.power == Power::Idle {
                self.set_power(id, Power::Active);
            }
            return Ok(None);
        }
        // Cancel any in-flight park/deep-park reclaim thread before resuming QEMU.
        p.power_gen.fetch_add(1, Ordering::AcqRel);
        Ok(Some(WakePlan {
            qmp,
            cgroup: p.cgroup.clone(),
            memory_reclaim,
            now,
        }))
    }

    fn finish_wake(&mut self, id: &str, now: u64) -> Option<AfterWake> {
        let cid = {
            let p = self.phones.get_mut(id)?;
            p.last_ok = now;
            p.park_stage = ParkStage::Awake;
            p.cid
        };
        self.set_power(id, Power::Active);
        self.journal.record(id, "phone.woken", "used while parked");
        Some(AfterWake {
            id: id.to_owned(),
            upstream: self.upstream(cid),
            wait: Duration::from_secs(self.config.tunables.wake_secs),
            clock_resync: self.on(Feature::ClockResync),
            journal: self.journal.clone(),
        })
    }

    /// Resumes phone `id` (QMP `cont`) and marks it used; the caller finishes the wake
    /// ([`AfterWake::finish`]) outside the lock. A phone that is not parked is only marked used.
    #[cfg(test)]
    pub(crate) fn wake(&mut self, id: &str) -> Result<Option<AfterWake>, String> {
        let Some(plan) = self.prepare_wake(id)? else {
            return Ok(None);
        };
        if plan.memory_reclaim
            && let Some(cg) = &plan.cgroup
        {
            set_zswap_writeback(cg, Writeback::Off);
        }
        host::qmp(&plan.qmp, "cont")
            .inspect_err(|e| self.journal.record(id, "phone.wake_failed", e))?;
        Ok(self.finish_wake(id, plan.now))
    }

    /// Applies a feature switch in memory and returns any parked phone ids to wake outside the
    /// lock (when `parking` is turned off).
    fn apply_feature(&mut self, f: Feature, value: Switch) -> Vec<String> {
        self.config.features.set(f, value, Source::Api);
        let ids: Vec<String> = self.phones.keys().cloned().collect();
        let mut to_wake = Vec::new();
        for id in ids {
            let Some(p) = self.phones.get(&id) else {
                continue;
            };
            match (f, value) {
                (Feature::Parking, Switch::Off) if p.power == Power::Parked => to_wake.push(id),
                (Feature::CpuPriority, Switch::Off) => {
                    if let Some(cg) = &p.cgroup
                        && let Err(e) = host::cgroup_write(cg, "cpu.weight", WEIGHT_IDLE)
                    {
                        log!("[fleet] {e}");
                    }
                }
                (Feature::CorePinning, Switch::Off) if !self.fast.is_empty() => {
                    if let Err(e) = host::pin(p.cgroup.as_deref(), p.pid, &self.all) {
                        log!("[fleet] {e}");
                    }
                }
                (Feature::CpuPriority, Switch::On) => self.apply_weight(p),
                (Feature::CorePinning, Switch::On) => self.apply_cpus(p),
                _ => {}
            }
        }
        to_wake
    }

    /// Turns a feature on or off for the running loop, undoing what it did where that is safe.
    #[cfg(test)]
    pub(crate) fn set_feature(&mut self, f: Feature, value: Switch) {
        for id in self.apply_feature(f, value) {
            match self.wake(&id) {
                Ok(after) => after.into_iter().for_each(AfterWake::spawn),
                Err(e) => log!("[fleet] {e}"),
            }
        }
    }

    fn maybe_deep_park(&mut self, id: &str, now: u64, t: &Tunables) {
        if !self.on(Feature::MemoryReclaim) || t.deep_park_secs == 0 {
            return;
        }
        let Some(p) = self.phones.get_mut(id) else {
            return;
        };
        let ParkStage::Parked { since } = p.park_stage else {
            return;
        };
        if now.saturating_sub(since) < t.deep_park_secs {
            return;
        }
        let Some(cgroup) = p.cgroup.clone() else {
            return;
        };
        p.park_stage = ParkStage::DeepParked;
        let expected_gen = p.power_gen.load(Ordering::Acquire);
        let power_gen = Arc::clone(&p.power_gen);
        spawn_reclaim(ReclaimJob {
            id: id.to_owned(),
            cgroup,
            amount: t.reclaim_on_deep_park.clone(),
            writeback: Some(Writeback::On),
            power_gen,
            expected_gen,
            label: "deep-parked",
        });
    }

    /// Non-QMP state machine work for one tick; returns `(to_wake, to_park)` to run outside lock.
    fn tick_plan(&mut self) -> (Vec<String>, Vec<String>) {
        let now = (self.clock)();
        let t = self.config.tunables.clone();
        let ids: Vec<String> = self.phones.keys().cloned().collect();
        let mut to_wake = Vec::new();
        let mut to_park = Vec::new();
        for id in &ids {
            let run = self.paths.run(id);
            if !run.join("pid").exists() {
                // Stopped by `vphone-fleet stop` in another process.
                self.forget(id);
                continue;
            }
            let Some(p) = self.phones.get_mut(id) else {
                continue;
            };
            if !Self::alive(p) {
                self.handle_dead(id, now);
                continue;
            }
            if p.cgroup.is_none() {
                p.cgroup = host::scope_cgroup(&self.cgroup_root, &run, p.pid);
                if p.cgroup.is_some() {
                    let p = &self.phones[id];
                    self.apply_weight(p);
                    self.apply_cpus(p);
                }
            }
            let Some(p) = self.phones.get_mut(id) else {
                continue;
            };
            let seen = fs::metadata(run.join("activity"))
                .and_then(|m| m.modified())
                .ok();
            let mut waking = false;
            if seen != p.activity {
                let first = p.activity.is_none();
                p.activity = seen;
                if !first {
                    to_wake.push(id.clone());
                    waking = true;
                }
            }
            let (power, quiet, booting) = {
                let p = &self.phones[id];
                (
                    p.power,
                    now.saturating_sub(p.last_used),
                    p.booting(now, t.boot_secs),
                )
            };
            if power == Power::Active && !waking && quiet >= t.idle_secs {
                self.set_power(id, Power::Idle);
            }
            if power == Power::Parked && !waking {
                self.maybe_deep_park(id, now, &t);
            }
            if self.on(Feature::Parking)
                && power != Power::Parked
                && !waking
                && !booting
                && quiet >= t.park_secs
            {
                to_park.push(id.clone());
            }
        }
        to_park.extend(self.lru_to_park(now, &t, &to_park));
        (to_wake, to_park)
    }

    fn handle_dead(&mut self, id: &str, now: u64) {
        let Some(p) = self.phones.get_mut(id) else {
            return;
        };
        let pid = p.pid;
        if !p.exit_recorded {
            p.exit_recorded = true;
            self.journal.record(
                id,
                "phone.exited",
                &format!("QEMU (pid {pid}) exited; its last words are in GET /phones/{id}/logs"),
            );
        }
        let Some(p) = self.phones.get(id) else {
            return;
        };
        if self.config.features.on(Feature::AutoRestart) && now >= p.started + RESTART_BACKOFF {
            match self.start(id) {
                Ok(_) => self.journal.record(
                    id,
                    "phone.restarted",
                    &format!("QEMU (pid {pid}) exited (auto_restart)"),
                ),
                Err(e) => self.journal.record(id, "phone.restart_failed", &e),
            }
        }
    }

    /// Least recently used non-booting awake phones past `max_awake`, excluding `already_parking`.
    fn lru_to_park(&self, now: u64, t: &Tunables, already_parking: &[String]) -> Vec<String> {
        if !self.on(Feature::Parking) {
            return Vec::new();
        }
        let mut awake: Vec<(&String, u64, bool)> = self
            .phones
            .iter()
            .filter(|(id, p)| p.power != Power::Parked && !already_parking.contains(id))
            .map(|(id, p)| (id, p.last_used, p.booting(now, t.boot_secs)))
            .collect();
        let excess = awake.len().saturating_sub(t.max_awake);
        if excess == 0 {
            return Vec::new();
        }
        // A phone still booting counts as awake but is never the one parked: a pause mid-boot
        // left its vphoned unstarted and `up` timed out.
        awake.retain(|(_, _, booting)| !booting);
        awake.sort_by_key(|(_, used, _)| *used);
        awake
            .into_iter()
            .take(excess)
            .map(|(id, _, _)| id.clone())
            .collect()
    }

    /// One pass of the loop (single-threaded test entrypoint; `serve` uses [`tick_step`] so QMP
    /// calls never hold the fleet mutex).
    #[cfg(test)]
    pub(crate) fn tick(&mut self) {
        self.adopt();
        let (to_wake, to_park) = self.tick_plan();
        for id in to_wake {
            match self.wake(&id) {
                Ok(after) => after.into_iter().for_each(AfterWake::spawn),
                Err(e) => log!("[fleet] waking {id} on use: {e}"),
            }
        }
        for id in to_park {
            // A failure is in the journal (phone.park_failed).
            let _ = self.park(&id);
        }
    }
}

enum ParkOutcome {
    Parked(String),
    UsedWhileParking(PathBuf),
    Gone,
}

struct WakePlan {
    qmp: PathBuf,
    cgroup: Option<PathBuf>,
    memory_reclaim: bool,
    now: u64,
}

/// Pauses phone `id` with QMP `stop` outside the fleet lock.
pub(crate) fn park_one(fleet: &Mutex<Fleet>, id: &str) -> Result<String, String> {
    let Some((qmp, last_used)) = lock(fleet).prepare_park(id)? else {
        return Ok(format!("phone {id} is already parked"));
    };
    if let Err(e) = host::qmp(&qmp, "stop") {
        lock(fleet).journal.record(id, "phone.park_failed", &e);
        return Err(e);
    }
    match lock(fleet).finish_park(id, last_used) {
        ParkOutcome::Parked(m) => Ok(m),
        ParkOutcome::UsedWhileParking(sock) => {
            let _ = host::qmp(&sock, "cont");
            Ok(format!("phone {id} used while parking; kept awake"))
        }
        ParkOutcome::Gone => Err(format!("phone {id} is not running")),
    }
}

/// Resumes phone `id` with QMP `cont` outside the fleet lock.
pub(crate) fn wake_one(fleet: &Mutex<Fleet>, id: &str) -> Result<Option<AfterWake>, String> {
    let Some(plan) = lock(fleet).prepare_wake(id)? else {
        return Ok(None);
    };
    if plan.memory_reclaim
        && let Some(cg) = &plan.cgroup
    {
        set_zswap_writeback(cg, Writeback::Off);
    }
    if let Err(e) = host::qmp(&plan.qmp, "cont") {
        lock(fleet).journal.record(id, "phone.wake_failed", &e);
        return Err(e);
    }
    Ok(lock(fleet).finish_wake(id, plan.now))
}

/// Adopts externally started phones, running QMP `query-status` outside the fleet lock.
pub(crate) fn adopt_external(fleet: &Mutex<Fleet>) {
    let candidates = lock(fleet).adopt_candidates();
    if candidates.is_empty() {
        return;
    }
    let adopted = candidates
        .into_iter()
        .map(|(id, pid, cid, sock)| {
            let paused = host::qmp(&sock, "query-status").is_ok_and(|s| s.contains("\"paused\""));
            let power = if paused { Power::Parked } else { Power::Idle };
            (id, pid, cid, power)
        })
        .collect();
    lock(fleet).finish_adopt(adopted);
}

/// One pass of the `serve` loop with all QMP I/O executed outside the fleet lock.
pub(crate) fn tick_step(fleet: &Mutex<Fleet>) {
    adopt_external(fleet);
    let (to_wake, to_park) = lock(fleet).tick_plan();
    for id in to_wake {
        match wake_one(fleet, &id) {
            Ok(after) => after.into_iter().for_each(AfterWake::spawn),
            Err(e) => log!("[fleet] waking {id} on use: {e}"),
        }
    }
    for id in to_park {
        let _ = park_one(fleet, &id);
    }
}

/// Switches a feature live and wakes parked phones outside the fleet lock when disabling parking.
pub(crate) fn set_feature_live(fleet: &Mutex<Fleet>, f: Feature, value: Switch) -> String {
    let (to_wake, features_json) = {
        let mut fl = lock(fleet);
        let to_wake = fl.apply_feature(f, value);
        (to_wake, fl.config.features.json())
    };
    for id in to_wake {
        match wake_one(fleet, &id) {
            Ok(after) => after.into_iter().for_each(AfterWake::spawn),
            Err(e) => log!("[fleet] {e}"),
        }
    }
    features_json
}

mod launch;
mod status;
#[cfg(test)]
mod tests;
