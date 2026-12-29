use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use ahash::AHashMap;
use crossbeam_channel::{unbounded, Sender};

use crate::command::Command;
use crate::Result;
use crate::events::{ControllerEvent, EventReceiver};
use crate::handle::ControllerHandle;
use crate::runtime::start_runtime_thread;
use crate::types::{AxisSnapshot, ButtonSnapshot, ControllerId, ControllerInfo};

/// Shared state used by the manager, the runtime loop and controller handles.
pub(crate) struct Inner {
    pub subscribers: Mutex<Vec<Sender<ControllerEvent>>>,
    pub controllers_info: RwLock<AHashMap<ControllerId, ControllerInfo>>,
    pub controller_axes: RwLock<AHashMap<ControllerId, TimedAxes>>,
    pub controller_buttons: RwLock<AHashMap<ControllerId, ButtonSnapshot>>,
    pub cmd_tx: Sender<Command>,
}

#[derive(Default)]
pub(crate) struct TimedAxes {
    pub values: AxisSnapshot,
    pub changed: [Option<Instant>; 2],
}

impl TimedAxes {
    pub fn update(&mut self, index: usize, value: f32, now: Instant) {
        // LX/LY and RX/RY have independent clocks. Re-reading the same state
        // or squeezing a trigger must not make a held stick look like new input.
        if index < 4 && self.values[index] != value {
            self.changed[index / 2] = Some(now);
        }
        self.values[index] = value;
    }
}

/// Manager responsible for discovering controllers and emitting events.
pub struct ControllerManager {
    pub(crate) inner: Arc<Inner>,
    runtime_progress: Arc<AtomicU64>,
}

impl ControllerManager {
    /// Creates a new manager and starts the background runtime thread.
    /// Blocks briefly until the initial device enumeration completes (up to 1s).
    pub fn new() -> Result<Self> {
        let (cmd_tx, cmd_rx) = unbounded::<Command>();
        let inner = Arc::new(Inner {
            subscribers: Mutex::new(Vec::new()),
            controllers_info: RwLock::new(AHashMap::new()),
            controller_axes: RwLock::new(AHashMap::new()),
            controller_buttons: RwLock::new(AHashMap::new()),
            cmd_tx,
        });

        let inner_clone = inner.clone();
        let runtime_progress = Arc::new(AtomicU64::new(0));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        start_runtime_thread(
            inner_clone,
            cmd_rx,
            Some(ready_tx),
            runtime_progress.clone(),
        );

        // Best-effort wait for the initial enumeration. Time out if backend fails.
        let _ = ready_rx.recv_timeout(Duration::from_secs(1));

        Ok(Self {
            inner,
            runtime_progress,
        })
    }

    /// Counts completed SDL event-loop iterations, including idle iterations.
    /// A separate watchdog can detect a blocked native SDL call from this counter.
    pub fn runtime_progress(&self) -> Arc<AtomicU64> {
        self.runtime_progress.clone()
    }

    /// Subscribes to controller events. Dropped subscribers are cleaned automatically.
    ///
    /// Axis traffic is limited; button and lifecycle transitions stay in the
    /// same FIFO even under pressure. Subscribers must drain or drop it.
    pub fn subscribe(&self) -> EventReceiver {
        let (tx, rx) = unbounded();
        if let Ok(mut subs) = self.inner.subscribers.lock() {
            subs.push(tx);
        }
        rx
    }

    /// Returns a snapshot of currently known controllers.
    pub fn controllers(&self) -> Vec<ControllerInfo> {
        if let Ok(map) = self.inner.controllers_info.read() {
            return map.values().cloned().collect();
        }
        Vec::new()
    }

    /// Returns the latest axis state observed directly by the SDL runtime.
    /// This state is independent of the event subscriber queue, so consumers
    /// can skip historical motion and recover from a dropped neutral event.
    pub fn axis_snapshots(&self) -> Vec<(ControllerId, AxisSnapshot)> {
        if let Ok(map) = self.inner.controller_axes.read() {
            return map.iter().map(|(id, axes)| (*id, axes.values)).collect();
        }
        Vec::new()
    }

    /// Visits the latest axis snapshots without allocating a per-tick buffer.
    pub fn for_each_axis_snapshot(
        &self,
        mut visitor: impl FnMut(ControllerId, AxisSnapshot),
    ) {
        self.for_each_timed_axis_snapshot(|id, axes, _| visitor(id, axes));
    }

    /// Includes the last change observed by SDL for the left and right sticks.
    pub fn for_each_timed_axis_snapshot(
        &self,
        mut visitor: impl FnMut(ControllerId, AxisSnapshot, [Option<Instant>; 2]),
    ) {
        if let Ok(map) = self.inner.controller_axes.read() {
            for (id, axes) in map.iter() {
                visitor(*id, axes.values, axes.changed);
            }
        }
    }

    /// Visits authoritative button state without waiting for queued events.
    pub fn for_each_button_snapshot(
        &self,
        mut visitor: impl FnMut(ControllerId, ButtonSnapshot),
    ) {
        if let Ok(map) = self.inner.controller_buttons.read() {
            for (id, buttons) in map.iter() {
                visitor(*id, *buttons);
            }
        }
    }

    /// Returns a handle to a controller by id if it is currently known.
    pub fn controller(&self, id: ControllerId) -> Option<ControllerHandle> {
        if let Ok(map) = self.inner.controllers_info.read() {
            if map.contains_key(&id) {
                return Some(ControllerHandle {
                    id,
                    inner: self.inner.clone(),
                });
            }
        }
        None
    }
}
