//! A macOS box's balloon controller (Memory): it sets the VZ balloon's
//! target from PID 1's memory samples, and shrinks it only under host
//! memory pressure. Sizes are MiB.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// The headroom over the guest's use under host pressure.
const MARGIN: u64 = 512;
/// The headroom once the host has stayed at normal for NORMAL_HOLD.
const RELAXED: u64 = 2048;
const NORMAL_HOLD: Duration = Duration::from_secs(30);
/// How long freed memory stays idle before it is ballooned. VZ releases
/// only ballooned pages the host has already compressed, which takes a
/// few seconds (2026-11-27-runtime-vz-gap-and-formatter.md).
const IDLE: Duration = Duration::from_secs(5);
/// Memory PSI `some avg10`, in hundredths of a percent, above which the
/// guest is under its own pressure.
const GUEST_PRESSURE: u64 = 500;

/// One memory stream sample (`init/firecracker.rs`, `memory_sample`).
pub(crate) struct Sample {
    available: u64,
    balloon: u64,
    pressure: u64,
}

impl Sample {
    pub(crate) fn decode(payload: &[u8]) -> Option<Self> {
        let (&[available, balloon, pressure], []) = payload.as_chunks::<8>() else {
            return None;
        };
        let [available, balloon, pressure] = [available, balloon, pressure].map(u64::from_be_bytes);
        Some(Sample {
            available: available >> 10,
            balloon: balloon >> 10,
            pressure,
        })
    }
}

/// Whether the host is under memory pressure: warn or critical.
pub(crate) fn host_pressure() -> bool {
    let mut level: nix::libc::c_int = 0;
    let mut size = size_of_val(&level);
    // SAFETY: the name is NUL-terminated and the output sized for an int.
    let read = unsafe {
        nix::libc::sysctlbyname(
            c"kern.memorystatus_vm_pressure_level".as_ptr(),
            (&raw mut level).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    read == 0 && level > 1
}

pub(crate) struct Controller {
    /// The box's `memory`: the balloon at 0.
    full: u64,
    target: u64,
    /// The balloon in the last sample.
    balloon: u64,
    /// The most the guest used since the last shrink.
    high: u64,
    /// The guest's use in the last IDLE: a peak in it is not yet idle.
    recent: VecDeque<(Instant, u64)>,
    /// When the host returned to normal, and whether the margin relaxed
    /// since.
    normal: Option<(Instant, bool)>,
}

impl Controller {
    pub(crate) fn new(full: u64) -> Self {
        Controller {
            full,
            target: full,
            balloon: 0,
            high: 0,
            recent: VecDeque::new(),
            normal: None,
        }
    }

    /// The balloon's new target, if it changes.
    pub(crate) fn sample(&mut self, sample: &Sample, pressure: bool, now: Instant) -> Option<u64> {
        // Against `memory`, not MemTotal, so the guest keeps the whole
        // margin: the kernel's reserved memory counts as use.
        let used = self.full.saturating_sub(sample.available + sample.balloon);
        // The guest took ballooned pages back, on OOM.
        let deflated = sample.balloon < self.balloon && sample.balloon < self.full - self.target;
        self.balloon = sample.balloon;
        self.high = self.high.max(used);
        self.recent.push_back((now, used));
        while self
            .recent
            .front()
            .is_some_and(|&(at, _)| now.duration_since(at) > IDLE)
        {
            self.recent.pop_front();
        }
        if pressure {
            self.normal = None;
        } else if self.normal.is_none() {
            self.normal = Some((now, false));
        }
        if deflated {
            let relaxed = self.normal.is_some_and(|(_, relaxed)| relaxed);
            return self.set(used + if relaxed { RELAXED } else { MARGIN });
        }
        if let Some((since, relaxed)) = self.normal {
            if relaxed || now.duration_since(since) < NORMAL_HOLD {
                return None;
            }
            self.normal = Some((since, true));
            if used + RELAXED <= self.target {
                return None;
            }
            return self.set(used + RELAXED);
        }
        // Only memory the guest used and then left alone for IDLE: never
        // a guest at a fresh peak.
        let peak = self.recent.iter().map(|&(_, used)| used).max()?;
        let wanted = peak + MARGIN;
        if wanted >= self.high.min(self.target) || sample.pressure > GUEST_PRESSURE {
            return None;
        }
        self.high = used;
        self.set(wanted)
    }

    fn set(&mut self, target: u64) -> Option<u64> {
        self.target = target.min(self.full);
        Some(self.target)
    }
}
