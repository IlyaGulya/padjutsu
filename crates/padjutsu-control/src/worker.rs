//! Async, coalescing performer worker.
//!
//! Runs `Performer` operations on a dedicated real-time thread, decoupling the
//! event loop from system input latency. macOS mouse movement has one further
//! delivery worker so a blocked `CGEventPost` cannot stall planning,
//! cancellation, key actions, or scrolling.
//!
//! The worker also coalesces consecutive `MouseMove` and `Scroll` commands.
//! Relative deltas can be summed, so a backlog needs one system post rather
//! than one post per missed tick.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{unbounded, Receiver, Sender, TrySendError};
use enigo::Button;

use crate::performer::{MouseMoveObservation, MouseTrace, Performer};
use crate::KeyCombo;

/// Commands sent to the worker thread.
#[derive(Debug, Clone)]
pub enum PerformerCmd {
    KeyTap(KeyCombo),
    KeyPress(KeyCombo),
    KeyRelease(KeyCombo),
    MouseMove {
        dx: i32,
        dy: i32,
    },
    ScrollX(f64),
    ScrollY(f64),
    TrackpadScroll {
        horizontal: f64,
        vertical: f64,
        zoom: bool,
    },
    MouseClick(Button),
    MouseDoubleClick(Button),
    MousePress(Button),
    MouseRelease(Button),
    #[cfg(target_os = "macos")]
    RawModifierPress(u16),
    #[cfg(target_os = "macos")]
    RawModifierRelease(u16),
}

const COMMAND_KIND_COUNT: usize = 13;
const COMMAND_QUEUE_LIMIT: usize = 1024;

#[derive(Debug, Clone, Copy)]
enum CommandKind {
    KeyTap,
    KeyPress,
    KeyRelease,
    MouseMove,
    ScrollX,
    ScrollY,
    TrackpadScroll,
    MouseClick,
    MouseDoubleClick,
    MousePress,
    MouseRelease,
    RawModifierPress,
    RawModifierRelease,
}

impl CommandKind {
    const ALL: [Self; COMMAND_KIND_COUNT] = [
        Self::KeyTap,
        Self::KeyPress,
        Self::KeyRelease,
        Self::MouseMove,
        Self::ScrollX,
        Self::ScrollY,
        Self::TrackpadScroll,
        Self::MouseClick,
        Self::MouseDoubleClick,
        Self::MousePress,
        Self::MouseRelease,
        Self::RawModifierPress,
        Self::RawModifierRelease,
    ];

    fn index(self) -> usize {
        self as usize
    }

    fn label(self) -> &'static str {
        match self {
            Self::KeyTap => "key_tap",
            Self::KeyPress => "key_press",
            Self::KeyRelease => "key_release",
            Self::MouseMove => "mouse_move",
            Self::ScrollX => "scroll_x",
            Self::ScrollY => "scroll_y",
            Self::TrackpadScroll => "trackpad_scroll",
            Self::MouseClick => "mouse_click",
            Self::MouseDoubleClick => "mouse_double_click",
            Self::MousePress => "mouse_press",
            Self::MouseRelease => "mouse_release",
            Self::RawModifierPress => "raw_modifier_press",
            Self::RawModifierRelease => "raw_modifier_release",
        }
    }
}

impl PerformerCmd {
    fn changes_held_state(&self) -> bool {
        match self {
            Self::KeyPress(_)
            | Self::KeyRelease(_)
            | Self::MousePress(_)
            | Self::MouseRelease(_) => true,
            #[cfg(target_os = "macos")]
            Self::RawModifierPress(_) | Self::RawModifierRelease(_) => true,
            _ => false,
        }
    }

    fn kind(&self) -> CommandKind {
        match self {
            Self::KeyTap(_) => CommandKind::KeyTap,
            Self::KeyPress(_) => CommandKind::KeyPress,
            Self::KeyRelease(_) => CommandKind::KeyRelease,
            Self::MouseMove { .. } => CommandKind::MouseMove,
            Self::ScrollX(_) => CommandKind::ScrollX,
            Self::ScrollY(_) => CommandKind::ScrollY,
            Self::TrackpadScroll { .. } => CommandKind::TrackpadScroll,
            Self::MouseClick(_) => CommandKind::MouseClick,
            Self::MouseDoubleClick(_) => CommandKind::MouseDoubleClick,
            Self::MousePress(_) => CommandKind::MousePress,
            Self::MouseRelease(_) => CommandKind::MouseRelease,
            #[cfg(target_os = "macos")]
            Self::RawModifierPress(_) => CommandKind::RawModifierPress,
            #[cfg(target_os = "macos")]
            Self::RawModifierRelease(_) => CommandKind::RawModifierRelease,
        }
    }
}

/// Handle to the worker thread. Drop to terminate the worker.
pub struct PerformerWorker {
    tx: Sender<QueuedCmd>,
    stop: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
    mouse_generation: Arc<AtomicU64>,
    next_sequence: AtomicU64,
    join: Option<thread::JoinHandle<()>>,
}

impl PerformerWorker {
    /// Spawn a worker thread that owns the given `Performer`.
    /// The worker thread sets itself to macOS realtime priority on macOS.
    pub fn spawn(mut performer: Performer) -> Self {
        let (tx, rx) = unbounded::<QueuedCmd>();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_w = stop.clone();
        let dropped = Arc::new(AtomicU64::new(0));
        let dropped_w = dropped.clone();
        let mouse_generation = performer.mouse_generation();
        let mouse_generation_w = mouse_generation.clone();
        let join = thread::Builder::new()
            .name("performer-worker".into())
            .stack_size(512 * 1024)
            .spawn(move || {
                #[cfg(target_os = "macos")]
                set_realtime_priority_4ms("performer-worker");
                run(&mut performer, rx, stop_w, dropped_w, mouse_generation_w);
            })
            .expect("failed to spawn performer worker");
        Self {
            tx,
            stop,
            dropped,
            mouse_generation,
            next_sequence: AtomicU64::new(1),
            join: Some(join),
        }
    }

    /// Keep a single FIFO so releases cannot overtake presses. Only physical
    /// hold transitions can exceed the limit, never motion or auto-repeat.
    pub fn try_send(
        &self,
        cmd: PerformerCmd,
    ) -> Result<(), TrySendError<PerformerCmd>> {
        self.enqueue(cmd, None)
    }

    pub fn try_send_move(
        &self,
        dx: i32,
        dy: i32,
        stick_changed_at: Option<Instant>,
    ) -> Result<(), TrySendError<PerformerCmd>> {
        self.enqueue(PerformerCmd::MouseMove { dx, dy }, stick_changed_at)
    }

    fn enqueue(
        &self,
        cmd: PerformerCmd,
        stick_changed_at: Option<Instant>,
    ) -> Result<(), TrySendError<PerformerCmd>> {
        if !cmd.changes_held_state() && self.tx.len() >= COMMAND_QUEUE_LIMIT {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return Err(TrySendError::Full(cmd));
        }
        let queued = QueuedCmd {
            cmd,
            stick_changed_at,
            enqueued_at: Instant::now(),
            mouse_generation: self.mouse_generation.load(Ordering::Acquire),
            sequence: self.next_sequence.fetch_add(1, Ordering::Relaxed),
        };
        match self.tx.try_send(queued) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(queued)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                Err(TrySendError::Full(queued.cmd))
            }
            Err(TrySendError::Disconnected(queued)) => {
                Err(TrySendError::Disconnected(queued.cmd))
            }
        }
    }

    /// Invalidates mouse movement already waiting behind a slow system post.
    /// The next fresh movement command automatically uses the new generation.
    pub fn cancel_mouse_motion(&self) {
        self.mouse_generation.fetch_add(1, Ordering::AcqRel);
    }
}

impl Drop for PerformerWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Send a no-op-ish wake to unblock recv if needed.
        let _ = self.tx.try_send(QueuedCmd {
            cmd: PerformerCmd::MouseMove { dx: 0, dy: 0 },
            stick_changed_at: None,
            enqueued_at: Instant::now(),
            mouse_generation: self.mouse_generation.load(Ordering::Acquire),
            sequence: self.next_sequence.fetch_add(1, Ordering::Relaxed),
        });
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

#[derive(Debug)]
struct QueuedCmd {
    cmd: PerformerCmd,
    stick_changed_at: Option<Instant>,
    enqueued_at: Instant,
    mouse_generation: u64,
    sequence: u64,
}

const MAX_CATCH_UP_DELTA_PX: f64 = 32.0;

fn clamp_mouse_catch_up(dx: i32, dy: i32) -> (i32, i32) {
    let dx_f = f64::from(dx);
    let dy_f = f64::from(dy);
    let length = dx_f.hypot(dy_f);
    if length <= MAX_CATCH_UP_DELTA_PX {
        return (dx, dy);
    }
    let scale = MAX_CATCH_UP_DELTA_PX / length;
    ((dx_f * scale).round() as i32, (dy_f * scale).round() as i32)
}

fn coalesce_trackpad_scroll(
    deltas: impl IntoIterator<Item = (f64, f64)>,
) -> (f64, f64) {
    deltas.into_iter().fold(
        (0.0, 0.0),
        |(horizontal, vertical), (next_horizontal, next_vertical)| {
            (horizontal + next_horizontal, vertical + next_vertical)
        },
    )
}

fn run(
    performer: &mut Performer,
    rx: Receiver<QueuedCmd>,
    stop: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
    mouse_generation: Arc<AtomicU64>,
) {
    let mut metrics = WorkerMetrics::new(metrics_enabled(), dropped);
    let mut batch: Vec<QueuedCmd> = Vec::with_capacity(16);
    while !stop.load(Ordering::Acquire) || !rx.is_empty() {
        // Block for at least one command.
        let first = match rx.recv() {
            Ok(c) => c,
            Err(_) => return,
        };

        // Drain everything currently queued so we can coalesce homogeneous
        // streams (mouse moves + scrolls) and execute the rest in order.
        batch.clear();
        batch.push(first);
        batch.extend(rx.try_iter().take(COMMAND_QUEUE_LIMIT - 1));

        metrics.record_batch(&batch);
        execute_batch(performer, &batch, &mouse_generation, &mut metrics);
        metrics.maybe_report(rx.len());
    }
}

// Never merge across a button, scroll, or other ordering barrier. Keep the
// original generation all the way to delivery, even if a neutral event races us.
fn mouse_segment(
    batch: &[QueuedCmd],
    generation: u64,
) -> (usize, i32, i32, Option<MouseTrace>) {
    let mut count = 0;
    let mut dx = 0i32;
    let mut dy = 0i32;
    let mut trace: Option<MouseTrace> = None;
    for item in batch {
        let PerformerCmd::MouseMove { dx: x, dy: y } = item.cmd else {
            break;
        };
        count += 1;
        if item.mouse_generation != generation {
            continue;
        }
        dx = dx.saturating_add(x);
        dy = dy.saturating_add(y);
        let current = trace.get_or_insert_with(|| MouseTrace {
            generation,
            stick_changed_at: None,
            cursor_before: None,
            first_sequence: item.sequence,
            last_sequence: item.sequence,
            command_count: 0,
            input_enqueued_at: item.enqueued_at,
            performer_started_at: Instant::now(),
        });
        current.command_count += 1;
        if let Some(t) = item.stick_changed_at {
            current.stick_changed_at =
                Some(current.stick_changed_at.map_or(t, |first| first.min(t)));
        }
        current.last_sequence = item.sequence;
    }
    (count, dx, dy, trace)
}

/// Execute a batch of commands, coalescing consecutive movement/scroll
/// commands into single posts to avoid catch-up tails under load.
fn execute_batch(
    performer: &mut Performer,
    batch: &[QueuedCmd],
    mouse_generation: &AtomicU64,
    metrics: &mut WorkerMetrics,
) {
    let mut i = 0;
    while i < batch.len() {
        match &batch[i].cmd {
            PerformerCmd::MouseMove { .. } => {
                // Coalesce all subsequent MouseMove commands into a single delta.
                let current_generation = mouse_generation.load(Ordering::Acquire);
                let (count, dx, dy, trace) =
                    mouse_segment(&batch[i..], current_generation);
                i += count;
                let Some(trace) = trace else {
                    metrics.record_cancelled_mouse_commands(count);
                    continue;
                };
                metrics.record_cancelled_mouse_commands(count - trace.command_count);
                metrics.record_coalesced(trace.command_count - 1);
                let (sum_dx, sum_dy) = clamp_mouse_catch_up(dx, dy);
                metrics.record_clamped_mouse_post((dx, dy) != (sum_dx, sum_dy));
                if sum_dx != 0 || sum_dy != 0 {
                    let started_at = metrics.start_execution();
                    let observation = performer
                        .mouse_move_observed(sum_dx, sum_dy, Some(trace))
                        .ok()
                        .flatten();
                    let elapsed =
                        metrics.record_execution(ExecutionKind::Mouse, started_at);
                    metrics
                        .record_command_execution(CommandKind::MouseMove, elapsed);
                    metrics.record_mouse(
                        sum_dx,
                        sum_dy,
                        trace.command_count,
                        trace.input_enqueued_at,
                        started_at,
                        observation,
                    );
                }
            }
            PerformerCmd::ScrollX(_) => {
                let segment_start = i;
                let mut sum: f64 = 0.0;
                while i < batch.len() {
                    if let PerformerCmd::ScrollX(v) = batch[i].cmd {
                        sum += v;
                        i += 1;
                    } else {
                        break;
                    }
                }
                if sum != 0.0 {
                    let started_at = metrics.start_execution();
                    let _ = performer.scroll_x(sum);
                    let elapsed =
                        metrics.record_execution(ExecutionKind::Scroll, started_at);
                    metrics.record_command_execution(CommandKind::ScrollX, elapsed);
                }
                metrics.record_coalesced(i - segment_start - 1);
            }
            PerformerCmd::ScrollY(_) => {
                let segment_start = i;
                let mut sum: f64 = 0.0;
                while i < batch.len() {
                    if let PerformerCmd::ScrollY(v) = batch[i].cmd {
                        sum += v;
                        i += 1;
                    } else {
                        break;
                    }
                }
                if sum != 0.0 {
                    let started_at = metrics.start_execution();
                    let _ = performer.scroll_y(sum);
                    let elapsed =
                        metrics.record_execution(ExecutionKind::Scroll, started_at);
                    metrics.record_command_execution(CommandKind::ScrollY, elapsed);
                }
                metrics.record_coalesced(i - segment_start - 1);
            }
            PerformerCmd::TrackpadScroll { zoom, .. } => {
                let segment_start = i;
                while i < batch.len()
                    && matches!(
                        batch[i].cmd,
                        PerformerCmd::TrackpadScroll {
                            zoom: next_zoom,
                            ..
                        } if next_zoom == *zoom
                    )
                {
                    i += 1;
                }
                let (horizontal, vertical) = coalesce_trackpad_scroll(
                    batch[segment_start..i].iter().filter_map(|queued| {
                        if let PerformerCmd::TrackpadScroll {
                            horizontal,
                            vertical,
                            ..
                        } = queued.cmd
                        {
                            Some((horizontal, vertical))
                        } else {
                            None
                        }
                    }),
                );
                if horizontal != 0.0 || vertical != 0.0 {
                    let started_at = metrics.start_execution();
                    let _ = performer.trackpad_scroll(horizontal, vertical, *zoom);
                    let elapsed =
                        metrics.record_execution(ExecutionKind::Scroll, started_at);
                    metrics.record_command_execution(
                        CommandKind::TrackpadScroll,
                        elapsed,
                    );
                }
                metrics.record_coalesced(i - segment_start - 1);
            }
            // Non-coalescing commands: execute one at a time.
            other => {
                let started_at = metrics.start_execution();
                let kind = other.kind();
                if let Err(error) = execute_one(performer, other) {
                    log::error!("[performer] {kind:?} failed: {error}");
                }
                let elapsed =
                    metrics.record_execution(ExecutionKind::Other, started_at);
                metrics.record_command_execution(kind, elapsed);
                i += 1;
            }
        }
    }
}

fn execute_one(performer: &mut Performer, cmd: &PerformerCmd) -> Result<(), String> {
    match cmd {
        PerformerCmd::KeyTap(k) => performer.perform(k),
        PerformerCmd::KeyPress(k) => performer.press(k),
        PerformerCmd::KeyRelease(k) => performer.release(k),
        PerformerCmd::MouseClick(b) => performer.mouse_click(*b),
        PerformerCmd::MouseDoubleClick(b) => performer.mouse_double_click(*b),
        PerformerCmd::MousePress(b) => performer.mouse_press(*b),
        PerformerCmd::MouseRelease(b) => performer.mouse_release(*b),
        #[cfg(target_os = "macos")]
        PerformerCmd::RawModifierPress(kc) => {
            return performer.raw_modifier_press(*kc)
        }
        #[cfg(target_os = "macos")]
        PerformerCmd::RawModifierRelease(kc) => {
            return performer.raw_modifier_release(*kc)
        }
        PerformerCmd::MouseMove { .. }
        | PerformerCmd::ScrollX(_)
        | PerformerCmd::ScrollY(_)
        | PerformerCmd::TrackpadScroll { .. } => {
            unreachable!("handled by execute_batch")
        }
    }
    .map_err(|error| error.to_string())
}

const LATENCY_BUCKETS_US: [u64; 12] = [
    25,
    50,
    100,
    250,
    500,
    1_000,
    2_000,
    4_000,
    8_000,
    16_000,
    32_000,
    u64::MAX,
];
const VALUE_BUCKETS: [u64; 12] = [1, 2, 4, 8, 12, 16, 24, 32, 48, 64, 96, u64::MAX];

#[derive(Clone, Copy)]
enum ExecutionKind {
    Mouse,
    Scroll,
    Other,
}

#[derive(Default)]
struct TimingStats {
    samples: u64,
    total_us: u128,
    max_us: u64,
    buckets: [u64; LATENCY_BUCKETS_US.len()],
}

impl TimingStats {
    fn record(&mut self, elapsed: Duration) {
        let elapsed_us = elapsed.as_micros().min(u128::from(u64::MAX)) as u64;
        self.samples += 1;
        self.total_us += u128::from(elapsed_us);
        self.max_us = self.max_us.max(elapsed_us);
        let bucket = LATENCY_BUCKETS_US
            .iter()
            .position(|upper| elapsed_us <= *upper)
            .unwrap_or(LATENCY_BUCKETS_US.len() - 1);
        self.buckets[bucket] += 1;
    }

    fn percentile(&self, percentile: u64) -> u64 {
        if self.samples == 0 {
            return 0;
        }
        let target = (self.samples * percentile).div_ceil(100);
        let mut accumulated = 0;
        for (index, count) in self.buckets.iter().enumerate() {
            accumulated += count;
            if accumulated >= target {
                return LATENCY_BUCKETS_US[index].min(self.max_us);
            }
        }
        self.max_us
    }

    fn summary(&self) -> String {
        let average = if self.samples == 0 {
            0
        } else {
            self.total_us / u128::from(self.samples)
        };
        format!(
            "n={},avg={},p95~{},p99~{},max={}",
            self.samples,
            average,
            self.percentile(95),
            self.percentile(99),
            self.max_us
        )
    }
}

#[derive(Default)]
struct ValueStats {
    samples: u64,
    total: u128,
    max: u64,
    buckets: [u64; VALUE_BUCKETS.len()],
}

impl ValueStats {
    fn record(&mut self, value: u64) {
        self.samples += 1;
        self.total += u128::from(value);
        self.max = self.max.max(value);
        let bucket = VALUE_BUCKETS
            .iter()
            .position(|upper| value <= *upper)
            .unwrap_or(VALUE_BUCKETS.len() - 1);
        self.buckets[bucket] += 1;
    }

    fn percentile(&self, percentile: u64) -> u64 {
        if self.samples == 0 {
            return 0;
        }
        let target = (self.samples * percentile).div_ceil(100);
        let mut accumulated = 0;
        for (index, count) in self.buckets.iter().enumerate() {
            accumulated += count;
            if accumulated >= target {
                return VALUE_BUCKETS[index].min(self.max);
            }
        }
        self.max
    }

    fn summary(&self) -> String {
        let average = if self.samples == 0 {
            0
        } else {
            self.total / u128::from(self.samples)
        };
        format!(
            "n={},avg={},p95~{},p99~{},max={}",
            self.samples,
            average,
            self.percentile(95),
            self.percentile(99),
            self.max
        )
    }
}

struct WorkerMetrics {
    enabled: bool,
    started_at: Instant,
    report_interval: Duration,
    dropped: Arc<AtomicU64>,
    batches: u64,
    commands: u64,
    executions: u64,
    coalesced: u64,
    max_batch: usize,
    queue_wait: TimingStats,
    queue_wait_over_4ms: u64,
    queue_wait_over_16ms: u64,
    mouse_post: TimingStats,
    mouse_post_over_4ms: u64,
    mouse_post_over_16ms: u64,
    mouse_post_over_50ms: u64,
    mouse_visual_warp_attempts: u64,
    mouse_visual_warps: u64,
    mouse_visual_warp_failures: u64,
    mouse_warp: TimingStats,
    mouse_warp_over_4ms: u64,
    mouse_warp_over_16ms: u64,
    mouse_warp_over_50ms: u64,
    mouse_post_interval: TimingStats,
    mouse_input_age: TimingStats,
    mouse_delta_axis: ValueStats,
    mouse_delta_change_axis: ValueStats,
    mouse_posted_delta_axis: ValueStats,
    mouse_prediction_extra_axis: ValueStats,
    mouse_prediction_clamped: u64,
    cursor_tracking_error_axis: ValueStats,
    cursor_stalled: u64,
    cursor_recovery_warps: u64,
    cursor_stall_sequence_max: u8,
    display_reconfiguration_events: u64,
    mouse_posts: u64,
    mouse_commands: u64,
    cancelled_mouse_commands: u64,
    clamped_mouse_posts: u64,
    max_mouse_commands_per_post: usize,
    last_mouse_post_at: Option<Instant>,
    last_mouse_delta: Option<(i32, i32)>,
    last_cursor: Option<(i32, i32)>,
    last_display_epoch: Option<u64>,
    scroll_post: TimingStats,
    other_execution: TimingStats,
    command_enqueued: [u64; COMMAND_KIND_COUNT],
    command_executions: [u64; COMMAND_KIND_COUNT],
    command_queue_wait: [TimingStats; COMMAND_KIND_COUNT],
    command_execution: [TimingStats; COMMAND_KIND_COUNT],
    command_queue_over_4ms: [u64; COMMAND_KIND_COUNT],
    command_queue_over_16ms: [u64; COMMAND_KIND_COUNT],
    command_execution_over_4ms: [u64; COMMAND_KIND_COUNT],
    command_execution_over_16ms: [u64; COMMAND_KIND_COUNT],
}

impl WorkerMetrics {
    fn new(enabled: bool, dropped: Arc<AtomicU64>) -> Self {
        Self {
            enabled,
            started_at: Instant::now(),
            report_interval: metrics_report_interval(),
            dropped,
            batches: 0,
            commands: 0,
            executions: 0,
            coalesced: 0,
            max_batch: 0,
            queue_wait: TimingStats::default(),
            queue_wait_over_4ms: 0,
            queue_wait_over_16ms: 0,
            mouse_post: TimingStats::default(),
            mouse_post_over_4ms: 0,
            mouse_post_over_16ms: 0,
            mouse_post_over_50ms: 0,
            mouse_visual_warp_attempts: 0,
            mouse_visual_warps: 0,
            mouse_visual_warp_failures: 0,
            mouse_warp: TimingStats::default(),
            mouse_warp_over_4ms: 0,
            mouse_warp_over_16ms: 0,
            mouse_warp_over_50ms: 0,
            mouse_post_interval: TimingStats::default(),
            mouse_input_age: TimingStats::default(),
            mouse_delta_axis: ValueStats::default(),
            mouse_delta_change_axis: ValueStats::default(),
            mouse_posted_delta_axis: ValueStats::default(),
            mouse_prediction_extra_axis: ValueStats::default(),
            mouse_prediction_clamped: 0,
            cursor_tracking_error_axis: ValueStats::default(),
            cursor_stalled: 0,
            cursor_recovery_warps: 0,
            cursor_stall_sequence_max: 0,
            display_reconfiguration_events: 0,
            mouse_posts: 0,
            mouse_commands: 0,
            cancelled_mouse_commands: 0,
            clamped_mouse_posts: 0,
            max_mouse_commands_per_post: 0,
            last_mouse_post_at: None,
            last_mouse_delta: None,
            last_cursor: None,
            last_display_epoch: None,
            scroll_post: TimingStats::default(),
            other_execution: TimingStats::default(),
            command_enqueued: [0; COMMAND_KIND_COUNT],
            command_executions: [0; COMMAND_KIND_COUNT],
            command_queue_wait: std::array::from_fn(|_| TimingStats::default()),
            command_execution: std::array::from_fn(|_| TimingStats::default()),
            command_queue_over_4ms: [0; COMMAND_KIND_COUNT],
            command_queue_over_16ms: [0; COMMAND_KIND_COUNT],
            command_execution_over_4ms: [0; COMMAND_KIND_COUNT],
            command_execution_over_16ms: [0; COMMAND_KIND_COUNT],
        }
    }

    fn record_batch(&mut self, batch: &[QueuedCmd]) {
        if !self.enabled {
            return;
        }
        self.batches += 1;
        self.commands += batch.len() as u64;
        self.max_batch = self.max_batch.max(batch.len());
        let now = Instant::now();
        for queued in batch {
            let wait = now.saturating_duration_since(queued.enqueued_at);
            let kind_index = queued.cmd.kind().index();
            self.command_enqueued[kind_index] += 1;
            self.command_queue_wait[kind_index].record(wait);
            self.command_queue_over_4ms[kind_index] +=
                u64::from(wait > Duration::from_millis(4));
            self.command_queue_over_16ms[kind_index] +=
                u64::from(wait > Duration::from_millis(16));
            self.queue_wait.record(wait);
            self.queue_wait_over_4ms += u64::from(wait > Duration::from_millis(4));
            self.queue_wait_over_16ms += u64::from(wait > Duration::from_millis(16));
        }
    }

    fn start_execution(&self) -> Option<Instant> {
        self.enabled.then(Instant::now)
    }

    fn record_execution(
        &mut self,
        kind: ExecutionKind,
        started_at: Option<Instant>,
    ) -> Option<Duration> {
        let started_at = started_at?;
        self.executions += 1;
        let elapsed = started_at.elapsed();
        match kind {
            ExecutionKind::Mouse => {
                self.mouse_post.record(elapsed);
                self.mouse_post_over_4ms +=
                    u64::from(elapsed > Duration::from_millis(4));
                self.mouse_post_over_16ms +=
                    u64::from(elapsed > Duration::from_millis(16));
                self.mouse_post_over_50ms +=
                    u64::from(elapsed > Duration::from_millis(50));
            }
            ExecutionKind::Scroll => self.scroll_post.record(elapsed),
            ExecutionKind::Other => self.other_execution.record(elapsed),
        }
        Some(elapsed)
    }

    fn record_command_execution(
        &mut self,
        kind: CommandKind,
        elapsed: Option<Duration>,
    ) {
        let Some(elapsed) = elapsed else {
            return;
        };
        let index = kind.index();
        self.command_executions[index] += 1;
        self.command_execution[index].record(elapsed);
        self.command_execution_over_4ms[index] +=
            u64::from(elapsed > Duration::from_millis(4));
        self.command_execution_over_16ms[index] +=
            u64::from(elapsed > Duration::from_millis(16));
    }

    fn record_mouse(
        &mut self,
        dx: i32,
        dy: i32,
        command_count: usize,
        oldest_enqueued_at: Instant,
        post_started_at: Option<Instant>,
        observation: Option<MouseMoveObservation>,
    ) {
        if !self.enabled {
            return;
        }
        let post_started_at = post_started_at.unwrap_or_else(Instant::now);
        self.mouse_posts += 1;
        self.mouse_commands += command_count as u64;
        self.max_mouse_commands_per_post =
            self.max_mouse_commands_per_post.max(command_count);
        self.mouse_input_age
            .record(post_started_at.saturating_duration_since(oldest_enqueued_at));
        if let Some(previous) = self.last_mouse_post_at {
            self.mouse_post_interval
                .record(post_started_at.saturating_duration_since(previous));
        }
        self.last_mouse_post_at = Some(post_started_at);

        let delta_axis = u64::from(dx.unsigned_abs().max(dy.unsigned_abs()));
        self.mouse_delta_axis.record(delta_axis);
        if let Some((previous_dx, previous_dy)) = self.last_mouse_delta {
            let change_axis = i64::from(dx)
                .abs_diff(i64::from(previous_dx))
                .max(i64::from(dy).abs_diff(i64::from(previous_dy)));
            self.mouse_delta_change_axis.record(change_axis);
        }

        let posted_delta = observation
            .map(|observation| (observation.posted_dx, observation.posted_dy))
            .unwrap_or((dx, dy));
        self.mouse_posted_delta_axis.record(u64::from(
            posted_delta
                .0
                .unsigned_abs()
                .max(posted_delta.1.unsigned_abs()),
        ));
        self.mouse_prediction_extra_axis.record(
            i64::from(posted_delta.0)
                .abs_diff(i64::from(dx))
                .max(i64::from(posted_delta.1).abs_diff(i64::from(dy))),
        );
        if let Some(observation) = observation {
            self.mouse_prediction_clamped +=
                u64::from(observation.prediction_clamped);
            self.mouse_visual_warp_attempts +=
                u64::from(observation.visual_warp_attempted);
            self.mouse_visual_warps += u64::from(observation.visual_warped);
            self.mouse_visual_warp_failures += u64::from(
                observation.visual_warp_attempted && !observation.visual_warped,
            );
            if observation.visual_warp_attempted {
                self.mouse_warp.record(observation.warp_duration);
                self.mouse_warp_over_4ms +=
                    u64::from(observation.warp_duration > Duration::from_millis(4));
                self.mouse_warp_over_16ms +=
                    u64::from(observation.warp_duration > Duration::from_millis(16));
                self.mouse_warp_over_50ms +=
                    u64::from(observation.warp_duration > Duration::from_millis(50));
            }
            self.cursor_recovery_warps += u64::from(observation.recovery_warped);
            self.cursor_stall_sequence_max = self
                .cursor_stall_sequence_max
                .max(observation.stalled_posts);
            if let Some(previous_epoch) = self.last_display_epoch {
                if observation.display_epoch != previous_epoch {
                    self.display_reconfiguration_events += observation
                        .display_epoch
                        .saturating_sub(previous_epoch)
                        .max(1);
                    // A display change may legitimately move the cursor. Do
                    // not report that system transition as a tracking error.
                    self.last_cursor = None;
                    self.last_mouse_delta = None;
                }
            }
            self.last_display_epoch = Some(observation.display_epoch);
            if let (Some((cursor_x, cursor_y)), Some((expected_dx, expected_dy))) =
                (self.last_cursor, self.last_mouse_delta)
            {
                let observed_dx = observation.x.saturating_sub(cursor_x);
                let observed_dy = observation.y.saturating_sub(cursor_y);
                let error_axis = i64::from(observed_dx)
                    .abs_diff(i64::from(expected_dx))
                    .max(i64::from(observed_dy).abs_diff(i64::from(expected_dy)));
                self.cursor_tracking_error_axis.record(error_axis);
                if observed_dx == 0
                    && observed_dy == 0
                    && (expected_dx != 0 || expected_dy != 0)
                {
                    self.cursor_stalled += 1;
                }
            }
            self.last_cursor = Some((observation.x, observation.y));
        }
        self.last_mouse_delta = Some(posted_delta);
    }

    fn record_coalesced(&mut self, count: usize) {
        if self.enabled {
            self.coalesced += count as u64;
        }
    }

    fn record_cancelled_mouse_commands(&mut self, count: usize) {
        if self.enabled {
            self.cancelled_mouse_commands += count as u64;
        }
    }

    fn record_clamped_mouse_post(&mut self, clamped: bool) {
        if self.enabled && clamped {
            self.clamped_mouse_posts += 1;
        }
    }

    fn maybe_report(&mut self, queue_len: usize) {
        if !self.enabled || self.started_at.elapsed() < self.report_interval {
            return;
        }
        let dropped = self.dropped.swap(0, Ordering::Relaxed);
        padjutsu_metrics::metric!(
            "performer",
            "[performer-metrics] window_ms={} batches={} commands={} executions={} coalesced={} dropped={} max_batch={} queue_len={} queue_wait_us({}) queue_wait_over_4ms={} queue_wait_over_16ms={} mouse_post_us({}) mouse_post_over_4ms={} mouse_post_over_16ms={} mouse_post_over_50ms={} mouse_visual_warp_attempts={} mouse_visual_warps={} mouse_visual_warp_failures={} mouse_warp_us({}) mouse_warp_over_4ms={} mouse_warp_over_16ms={} mouse_warp_over_50ms={} mouse_interval_us({}) mouse_input_age_us({}) mouse_delta_axis_px({}) mouse_delta_change_axis_px({}) mouse_posted_delta_axis_px({}) mouse_prediction_extra_axis_px({}) mouse_prediction_clamped={} cursor_tracking_error_axis_px({}) cursor_stalled={} cursor_recovery_warps={} cursor_stall_sequence_max={} display_epoch={} display_reconfiguration_events={} mouse_posts={} mouse_commands={} cancelled_mouse_commands={} clamped_mouse_posts={} max_mouse_commands_per_post={} scroll_post_us({}) other_execution_us({})",
            self.started_at.elapsed().as_millis(),
            self.batches,
            self.commands,
            self.executions,
            self.coalesced,
            dropped,
            self.max_batch,
            queue_len,
            self.queue_wait.summary(),
            self.queue_wait_over_4ms,
            self.queue_wait_over_16ms,
            self.mouse_post.summary(),
            self.mouse_post_over_4ms,
            self.mouse_post_over_16ms,
            self.mouse_post_over_50ms,
            self.mouse_visual_warp_attempts,
            self.mouse_visual_warps,
            self.mouse_visual_warp_failures,
            self.mouse_warp.summary(),
            self.mouse_warp_over_4ms,
            self.mouse_warp_over_16ms,
            self.mouse_warp_over_50ms,
            self.mouse_post_interval.summary(),
            self.mouse_input_age.summary(),
            self.mouse_delta_axis.summary(),
            self.mouse_delta_change_axis.summary(),
            self.mouse_posted_delta_axis.summary(),
            self.mouse_prediction_extra_axis.summary(),
            self.mouse_prediction_clamped,
            self.cursor_tracking_error_axis.summary(),
            self.cursor_stalled,
            self.cursor_recovery_warps,
            self.cursor_stall_sequence_max,
            self.last_display_epoch.unwrap_or(0),
            self.display_reconfiguration_events,
            self.mouse_posts,
            self.mouse_commands,
            self.cancelled_mouse_commands,
            self.clamped_mouse_posts,
            self.max_mouse_commands_per_post,
            self.scroll_post.summary(),
            self.other_execution.summary(),
        );
        for kind in CommandKind::ALL {
            let index = kind.index();
            if self.command_enqueued[index] == 0
                && self.command_executions[index] == 0
            {
                continue;
            }
            padjutsu_metrics::metric!(
                "performer-command",
                "[performer-command-metrics] kind={} enqueued={} executions={} queue_wait_us({}) queue_over_4ms={} queue_over_16ms={} execution_us({}) execution_over_4ms={} execution_over_16ms={}",
                kind.label(),
                self.command_enqueued[index],
                self.command_executions[index],
                self.command_queue_wait[index].summary(),
                self.command_queue_over_4ms[index],
                self.command_queue_over_16ms[index],
                self.command_execution[index].summary(),
                self.command_execution_over_4ms[index],
                self.command_execution_over_16ms[index],
            );
        }
        let dropped = self.dropped.clone();
        let last_mouse_post_at = self.last_mouse_post_at;
        let last_mouse_delta = self.last_mouse_delta;
        let last_cursor = self.last_cursor;
        let last_display_epoch = self.last_display_epoch;
        *self = Self::new(true, dropped);
        self.last_mouse_post_at = last_mouse_post_at;
        self.last_mouse_delta = last_mouse_delta;
        self.last_cursor = last_cursor;
        self.last_display_epoch = last_display_epoch;
    }
}

fn metrics_enabled() -> bool {
    padjutsu_metrics::enabled()
}

fn metrics_report_interval() -> Duration {
    padjutsu_metrics::report_interval()
}

// --- macOS realtime priority for the performer worker thread ---

#[cfg(target_os = "macos")]
pub(crate) fn set_realtime_priority_4ms(name: &str) {
    use std::os::raw::c_int;

    type KernReturnT = c_int;
    type MachPortT = u32;
    type ThreadActT = MachPortT;
    type ThreadPolicyFlavorT = c_int;
    type MachMsgTypeNumberT = u32;

    const THREAD_TIME_CONSTRAINT_POLICY: ThreadPolicyFlavorT = 2;
    const THREAD_TIME_CONSTRAINT_POLICY_COUNT: MachMsgTypeNumberT = 4;
    const KERN_SUCCESS: KernReturnT = 0;

    #[repr(C)]
    struct ThreadTimeConstraintPolicy {
        period: u32,
        computation: u32,
        constraint: u32,
        preemptible: u32,
    }

    #[repr(C)]
    struct MachTimebaseInfo {
        numer: u32,
        denom: u32,
    }

    extern "C" {
        fn mach_thread_self() -> ThreadActT;
        fn thread_policy_set(
            thread: ThreadActT,
            flavor: ThreadPolicyFlavorT,
            policy_info: *const ThreadTimeConstraintPolicy,
            count: MachMsgTypeNumberT,
        ) -> KernReturnT;
        fn mach_timebase_info(info: *mut MachTimebaseInfo) -> KernReturnT;
    }

    fn ns_to_abs(ns: u64) -> u32 {
        let mut info = MachTimebaseInfo { numer: 0, denom: 0 };
        unsafe {
            mach_timebase_info(&mut info);
        }
        (ns * info.denom as u64 / info.numer as u64) as u32
    }

    // Performer worker has a slightly larger budget than gamepad runtime
    // because CGEventPost can take a few ms under load.
    let policy = ThreadTimeConstraintPolicy {
        period: ns_to_abs(4_000_000), // 4ms scheduling period
        computation: ns_to_abs(1_000_000), // 1ms computation per period
        constraint: ns_to_abs(2_000_000), // 2ms deadline within period
        preemptible: 1,
    };
    let thread = unsafe { mach_thread_self() };
    let kr = unsafe {
        thread_policy_set(
            thread,
            THREAD_TIME_CONSTRAINT_POLICY,
            &policy,
            THREAD_TIME_CONSTRAINT_POLICY_COUNT,
        )
    };
    if kr == KERN_SUCCESS {
        eprintln!("[{name}] realtime priority set");
        padjutsu_metrics::metric!(
            "thread-policy",
            "[thread-policy-metrics] name={} requested=time_constraint result=success",
            name,
        );
    } else {
        eprintln!("[{name}] failed to set RT priority: {kr}");
        padjutsu_metrics::metric!(
            "thread-policy",
            "[thread-policy-metrics] name={} requested=time_constraint result=failure kern_return={}",
            name,
            kr,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue() -> (PerformerWorker, Receiver<QueuedCmd>) {
        let (tx, rx) = unbounded();
        let worker = PerformerWorker {
            tx,
            stop: Arc::new(AtomicBool::new(false)),
            dropped: Arc::new(AtomicU64::new(0)),
            mouse_generation: Arc::new(AtomicU64::new(0)),
            next_sequence: AtomicU64::new(1),
            join: None,
        };
        (worker, rx)
    }

    #[test]
    fn saturated_worker_keeps_press_release_order() {
        let (worker, rx) = queue();
        for _ in 0..COMMAND_QUEUE_LIMIT {
            worker
                .try_send(PerformerCmd::MouseMove { dx: 2, dy: 0 })
                .unwrap();
        }
        assert!(matches!(
            worker.try_send(PerformerCmd::ScrollX(1.0)),
            Err(TrySendError::Full(_))
        ));
        let key = KeyCombo::from_key(crate::Key::Unicode('a'));
        worker
            .try_send(PerformerCmd::KeyPress(key.clone()))
            .unwrap();
        worker
            .try_send(PerformerCmd::MousePress(Button::Left))
            .unwrap();
        worker.try_send(PerformerCmd::KeyRelease(key)).unwrap();
        worker
            .try_send(PerformerCmd::MouseRelease(Button::Left))
            .unwrap();
        let tail: Vec<_> = rx
            .try_iter()
            .skip(COMMAND_QUEUE_LIMIT)
            .map(|item| item.cmd)
            .collect();
        assert!(matches!(
            tail.as_slice(),
            [
                PerformerCmd::KeyPress(_),
                PerformerCmd::MousePress(_),
                PerformerCmd::KeyRelease(_),
                PerformerCmd::MouseRelease(_)
            ]
        ));
        assert_eq!(worker.dropped.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn cancelling_mouse_motion_invalidates_already_queued_commands() {
        let (worker, rx) = queue();
        let t = Instant::now();
        worker
            .try_send_move(10, 0, Some(t - Duration::from_millis(10)))
            .unwrap();
        worker.cancel_mouse_motion();
        worker.try_send_move(2, 0, Some(t)).unwrap();

        let batch: Vec<_> = rx.try_iter().collect();
        let (count, dx, dy, trace) = mouse_segment(&batch, 1);
        assert_eq!((count, dx, dy), (2, 2, 0));
        let trace = trace.unwrap();
        assert_eq!(trace.stick_changed_at, Some(t));
        assert_eq!(
            (trace.generation, trace.first_sequence, trace.command_count),
            (1, 2, 1)
        );
        assert!(mouse_segment(&batch, 2).3.is_none());
    }

    #[test]
    fn catch_up_delta_is_bounded_without_turning_it_diagonal() {
        assert_eq!(clamp_mouse_catch_up(125, -80), (27, -17));
        assert_eq!(clamp_mouse_catch_up(64, 32), (29, 14));
        assert_eq!(clamp_mouse_catch_up(23, -12), (23, -12));
    }

    #[test]
    fn coalesce_mouse_moves_sums_deltas() {
        let cmds = vec![
            PerformerCmd::MouseMove { dx: 5, dy: 0 },
            PerformerCmd::MouseMove { dx: 3, dy: 2 },
            PerformerCmd::MouseMove { dx: -1, dy: -1 },
        ];
        let (worker, rx) = queue();
        for cmd in cmds {
            worker.try_send(cmd).unwrap();
        }
        let batch: Vec<_> = rx.try_iter().collect();
        let (count, dx, dy, trace) = mouse_segment(&batch, 0);
        assert_eq!((count, dx, dy), (3, 7, 1));
        assert_eq!(trace.unwrap().last_sequence, 3);
    }

    #[test]
    fn coalesce_trackpad_scroll_sums_both_axes() {
        let deltas = [(1.5, 2.0), (-0.25, 4.0), (3.0, -1.0)];
        assert_eq!(coalesce_trackpad_scroll(deltas), (4.25, 5.0));
    }

    #[test]
    fn coalesce_breaks_at_non_movement() {
        let cmds = [
            PerformerCmd::MouseMove { dx: 5, dy: 0 },
            PerformerCmd::MouseClick(Button::Left),
            PerformerCmd::MouseMove { dx: 3, dy: 0 },
        ];
        let (worker, rx) = queue();
        for cmd in cmds {
            worker.try_send(cmd).unwrap();
        }
        let batch: Vec<_> = rx.try_iter().collect();
        let (count, dx, _, _) = mouse_segment(&batch, 0);
        assert_eq!((count, dx), (1, 5));
        assert_eq!(mouse_segment(&batch[count + 1..], 0).1, 3);
    }

    #[test]
    fn timing_stats_report_bucketed_percentiles() {
        let mut stats = TimingStats::default();
        for micros in [10, 20, 30, 60, 120, 300, 700, 1_500, 5_000, 20_000] {
            stats.record(Duration::from_micros(micros));
        }

        assert_eq!(stats.samples, 10);
        assert_eq!(stats.max_us, 20_000);
        assert_eq!(stats.percentile(50), 250);
        assert_eq!(stats.percentile(95), 20_000);
        assert_eq!(stats.percentile(99), 20_000);
    }

    #[test]
    fn mouse_metrics_detect_cursor_that_did_not_apply_previous_delta() {
        let now = Instant::now();
        let mut metrics = WorkerMetrics::new(true, Arc::new(AtomicU64::new(0)));
        metrics.record_mouse(
            5,
            0,
            1,
            now,
            Some(now),
            Some(MouseMoveObservation {
                x: 100,
                y: 100,
                posted_dx: 5,
                posted_dy: 0,
                prediction_clamped: false,
                recovery_warped: false,
                visual_warp_attempted: true,
                visual_warped: true,
                stalled_posts: 0,
                warp_duration: Duration::from_millis(2),
                display_epoch: 0,
            }),
        );
        metrics.record_mouse(
            5,
            0,
            2,
            now + Duration::from_millis(7),
            Some(now + Duration::from_millis(8)),
            Some(MouseMoveObservation {
                x: 100,
                y: 100,
                posted_dx: 10,
                posted_dy: 0,
                prediction_clamped: true,
                recovery_warped: true,
                visual_warp_attempted: true,
                visual_warped: true,
                stalled_posts: 2,
                warp_duration: Duration::from_millis(10),
                display_epoch: 0,
            }),
        );

        assert_eq!(metrics.cursor_stalled, 1);
        assert_eq!(metrics.cursor_tracking_error_axis.max, 5);
        assert_eq!(metrics.mouse_posted_delta_axis.max, 10);
        assert_eq!(metrics.mouse_prediction_extra_axis.max, 5);
        assert_eq!(metrics.mouse_prediction_clamped, 1);
        assert_eq!(metrics.cursor_recovery_warps, 1);
        assert_eq!(metrics.mouse_visual_warp_attempts, 2);
        assert_eq!(metrics.mouse_visual_warps, 2);
        assert_eq!(metrics.mouse_visual_warp_failures, 0);
        assert_eq!(metrics.mouse_warp_over_4ms, 1);
        assert_eq!(metrics.cursor_stall_sequence_max, 2);
        assert_eq!(metrics.mouse_post_interval.max_us, 8_000);
        assert_eq!(metrics.max_mouse_commands_per_post, 2);
    }

    #[test]
    fn mouse_metrics_count_rare_slow_posts_outside_percentiles() {
        let mut metrics = WorkerMetrics::new(true, Arc::new(AtomicU64::new(0)));
        let started_at = Instant::now() - Duration::from_millis(60);

        metrics.record_execution(ExecutionKind::Mouse, Some(started_at));

        assert_eq!(metrics.mouse_post_over_4ms, 1);
        assert_eq!(metrics.mouse_post_over_16ms, 1);
        assert_eq!(metrics.mouse_post_over_50ms, 1);
    }

    #[test]
    fn display_reconfiguration_resets_cursor_tracking_baseline() {
        let now = Instant::now();
        let mut metrics = WorkerMetrics::new(true, Arc::new(AtomicU64::new(0)));
        metrics.record_mouse(
            5,
            0,
            1,
            now,
            Some(now),
            Some(MouseMoveObservation {
                x: 100,
                y: 100,
                posted_dx: 5,
                posted_dy: 0,
                prediction_clamped: false,
                recovery_warped: false,
                visual_warp_attempted: false,
                visual_warped: false,
                stalled_posts: 0,
                warp_duration: Duration::ZERO,
                display_epoch: 0,
            }),
        );
        metrics.record_mouse(
            5,
            0,
            1,
            now,
            Some(now),
            Some(MouseMoveObservation {
                x: 500,
                y: 500,
                posted_dx: 5,
                posted_dy: 0,
                prediction_clamped: false,
                recovery_warped: false,
                visual_warp_attempted: false,
                visual_warped: false,
                stalled_posts: 0,
                warp_duration: Duration::ZERO,
                display_epoch: 1,
            }),
        );

        assert_eq!(metrics.display_reconfiguration_events, 1);
        assert_eq!(metrics.cursor_tracking_error_axis.samples, 0);
        assert_eq!(metrics.cursor_stalled, 0);
    }
}
