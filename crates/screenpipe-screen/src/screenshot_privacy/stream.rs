// screenpipe — AI that knows everything you've seen, said, or heard
// https://screenpipe.com

//! Persistent whole-display screenshot source. This owns no HD handles,
//! encoder, or recording cadence. Native callbacks retain one IOSurface; pixel
//! conversion remains on the existing screenshot worker, at the save cadence.

use anyhow::{anyhow, ensure, Result};
use cidre::sc::stream::{Delegate, Output};
use cidre::{arc, cg, cm, cv, define_obj_type, dispatch, ns, objc, sc};
use once_cell::sync::Lazy;
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex,
};
use tokio::sync::Notify;

static SLOTS: Lazy<Mutex<HashMap<u32, Arc<Slot>>>> = Lazy::new(|| Mutex::new(HashMap::new()));

static SOURCE_OWNERS: Lazy<Mutex<HashMap<u32, u64>>> = Lazy::new(|| Mutex::new(HashMap::new()));
static NEXT_SOURCE_OWNER: AtomicU64 = AtomicU64::new(0);

/// Own the background screenshot source for one monitor recording session.
/// Source recreation inside that session does not release its ownership.
pub struct SourceOwner {
    id: u32,
    token: u64,
}

/// A replacement recording task retires the previous session's cached source.
/// Dropping an older task can never stop the replacement task's source.
pub fn own_source(id: u32) -> SourceOwner {
    let token = NEXT_SOURCE_OWNER.fetch_add(1, Ordering::Relaxed);
    let mut owners = SOURCE_OWNERS.lock().unwrap_or_else(|e| e.into_inner());
    owners.insert(id, token);
    invalidate(id);
    SourceOwner { id, token }
}

impl Drop for SourceOwner {
    fn drop(&mut self) {
        let mut owners = SOURCE_OWNERS.lock().unwrap_or_else(|e| e.into_inner());
        if owners.get(&self.id) == Some(&self.token) {
            owners.remove(&self.id);
            invalidate(self.id);
        }
    }
}

pub(super) struct Slot {
    id: u32,
    active: AtomicBool,
    screenshot_generation: u64,
    stream: Mutex<Option<Arc<NativeStream>>>,
    sequence: Arc<AtomicU64>,
    #[cfg(feature = "screenshot-benchmark")]
    pub(super) benchmark: Arc<StreamBenchmark>,
    pub(super) producer: Mutex<Option<Arc<super::macos::Producer>>>,
    pub(super) cancelled: Notify,
    /// What the producer last asked the native stream to omit. Read when
    /// choosing a source, never per callback.
    pub(super) omit: Mutex<OmitRequest>,
    /// A replacement's native start is outstanding. Cleared only by its
    /// completion; a new slot after invalidation starts clear.
    replacement_start: Arc<AtomicBool>,
}

impl Slot {
    fn new(id: u32, screenshot_generation: u64) -> Self {
        Self {
            id,
            active: AtomicBool::new(true),
            screenshot_generation,
            stream: Mutex::new(None),
            sequence: Arc::new(AtomicU64::new(0)),
            #[cfg(feature = "screenshot-benchmark")]
            benchmark: Arc::new(StreamBenchmark::default()),
            producer: Mutex::new(None),
            cancelled: Notify::new(),
            omit: Mutex::new(OmitRequest::default()),
            replacement_start: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(super) fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
            && self.screenshot_generation == crate::stream_invalidation::screenshot_generation()
    }
}

#[derive(Default)]
pub(super) struct OmitRequest {
    /// Excluded `(window id, pid)` surfaces to omit, sorted.
    pub wanted: Vec<(u32, i32)>,
    /// The live stream omits a surface that is now allowed: replace it now.
    pub urgent: bool,
    /// Last time a source with a different omission set was attempted.
    pub attempted: Option<std::time::Instant>,
    /// That attempt failed; failures are spaced even when urgent.
    pub failed: bool,
    /// A replacement is starting off the frame path. At most one at a time.
    pub pending: bool,
}

pub(super) fn slot(id: u32) -> Arc<Slot> {
    let mut slots = SLOTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = slots.get(&id).filter(|slot| slot.is_active()) {
        return existing.clone();
    }
    let slot = Arc::new(Slot::new(
        id,
        crate::stream_invalidation::screenshot_generation(),
    ));
    let stale = slots.insert(id, slot.clone());
    drop(slots);
    if let Some(stale) = stale {
        close(stale);
    }
    slot
}

pub(super) fn suspend(slot: &Slot) {
    let removed = slot.stream.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(native) = removed {
        native.shared.disable();
        drop(native);
    }
}

fn close(slot: Arc<Slot>) {
    slot.active.store(false, Ordering::Release);
    slot.cancelled.notify_waiters();
    let stream = slot.stream.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(stream) = stream {
        stream.shared.disable();
        drop(stream);
    }
}

pub(crate) fn invalidate(id: u32) {
    let removed = SLOTS.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
    if let Some(slot) = removed {
        close(slot);
    }
}

pub(crate) fn invalidate_stale() {
    let mut slots = SLOTS.lock().unwrap_or_else(|e| e.into_inner());
    let generation = crate::stream_invalidation::screenshot_generation();
    let stale: Vec<_> = slots
        .extract_if(|_, slot| slot.screenshot_generation != generation)
        .map(|(_, slot)| slot)
        .collect();
    let kept = slots.len();
    drop(slots);
    tracing::info!(
        generation,
        retired = stale.len(),
        kept,
        "retiring stale screenshot streams"
    );
    for slot in stale {
        close(slot);
    }
}

pub(crate) fn invalidate_all() {
    let removed = std::mem::take(&mut *SLOTS.lock().unwrap_or_else(|e| e.into_inner()));
    for (_, slot) in removed {
        close(slot);
    }
}

pub(crate) fn sequence(id: u32) -> Option<u64> {
    let slots = SLOTS.lock().ok()?;
    let slot = slots.get(&id)?;
    let stream = slot.stream.lock().ok()?;
    // An initializing source has no native callbacks to monitor yet.
    stream.as_ref()?;
    Some(slot.sequence.load(Ordering::Acquire))
}

pub(super) fn existing_slot(id: u32) -> Option<Arc<Slot>> {
    SLOTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .cloned()
}

#[cfg(feature = "screenshot-benchmark")]
#[derive(Default)]
pub(super) struct StreamBenchmark {
    callbacks: AtomicU64,
    native_arrivals: AtomicU64,
    native_buffer_publications: AtomicU64,
    pub(super) prepared: super::BenchmarkFrameKeys,
    pub(super) redaction_work: super::BenchmarkFrameKeys,
}

#[cfg(feature = "screenshot-benchmark")]
pub(super) fn benchmark_counters(id: u32) -> Option<super::ScreenshotBenchmarkCounters> {
    let slot = existing_slot(id)?;
    let counts = &slot.benchmark;
    let (redaction_distinct, redaction_repeated) = counts.redaction_work.counts();
    Some(super::ScreenshotBenchmarkCounters {
        callbacks: counts.callbacks.load(Ordering::Relaxed),
        native_arrivals: counts.native_arrivals.load(Ordering::Relaxed),
        native_buffer_publications: counts.native_buffer_publications.load(Ordering::Relaxed),
        cache_publications: counts.prepared.counts().0,
        redaction_distinct,
        redaction_repeated,
    })
}

// CoreVideo reference counting is thread safe. A retained SCK image owns an
// immutable IOSurface until released. Only the serialized screenshot worker
// locks its base address for reading; callbacks never access its bytes.
#[derive(Clone)]
pub(super) struct NativeFrame(
    pub(super) arc::R<cv::ImageBuf>,
    #[cfg(feature = "screenshot-benchmark")] pub(super) u64,
);
impl NativeFrame {
    pub(super) fn new(buffer: arc::R<cv::ImageBuf>) -> Self {
        Self(
            buffer,
            #[cfg(feature = "screenshot-benchmark")]
            0,
        )
    }
}

unsafe impl Send for NativeFrame {}
// Consumers clone the retained immutable buffer, then read it only on the
// serialized rendering worker. The producer and callbacks never lock its bytes.
unsafe impl Sync for NativeFrame {}

#[derive(Default)]
struct State {
    frame: Option<NativeFrame>,
    observed: Option<cm::Time>,
    received_at: Option<chrono::DateTime<chrono::Utc>>,
    revision: u64,
    error: Option<String>,
}

impl State {
    fn observe(&mut self, status: Option<i64>, frame: Option<NativeFrame>, pts: cm::Time) {
        self.revision = self.revision.wrapping_add(1);
        match status {
            Some(value) if value == sc::FrameStatus::Complete as i64 => {
                self.frame = frame;
                self.received_at = Some(chrono::Utc::now());
                self.observed = pts.is_valid().then_some(pts);
            }
            Some(value) if value == sc::FrameStatus::Idle as i64 && self.frame.is_some() => {
                if pts.is_valid() {
                    self.observed = Some(pts);
                    self.received_at = Some(chrono::Utc::now());
                }
            }
            _ => {
                self.frame = None;
                self.observed = None;
                self.received_at = None;
            }
        }
    }

    fn image(&self) -> Option<(NativeFrame, Option<cm::Time>, chrono::DateTime<chrono::Utc>)> {
        Some((
            self.frame.as_ref()?.clone(),
            self.observed,
            self.received_at?,
        ))
    }
}

struct Shared {
    enabled: AtomicBool,
    state: Mutex<State>,
    sequence: Arc<AtomicU64>,
    #[cfg(feature = "screenshot-benchmark")]
    benchmark: Arc<StreamBenchmark>,
    changed: Notify,
}

impl Shared {
    fn disable(&self) {
        self.enabled.store(false, Ordering::Release);
        *self.state.lock().unwrap_or_else(|e| e.into_inner()) = State::default();
        self.changed.notify_waiters();
    }
}

define_obj_type!(
    Receiver + sc::stream::OutputImpl + sc::stream::DelegateImpl,
    Arc<Shared>,
    SCREENSHOT_RECEIVER
);
impl sc::stream::Output for Receiver {}
impl sc::stream::Delegate for Receiver {}
// The output contains only synchronized Rust state; delivery uses one serial
// dispatch queue. No native objects in its ivar are mutated across threads.
unsafe impl Send for Receiver {}
unsafe impl Sync for Receiver {}

#[objc::add_methods]
impl sc::stream::DelegateImpl for Receiver {
    extern "C" fn impl_stream_did_stop_with_err(
        &mut self,
        _cmd: Option<&objc::Sel>,
        _stream: &sc::Stream,
        error: &ns::Error,
    ) {
        let shared = self.inner();
        let cause = format!("{error:?}");
        tracing::warn!(error = %cause, screenshot_outcome = "unavailable", "native screenshot stream stopped");
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.frame = None;
        state.observed = None;
        state.error = Some(cause);
        drop(state);
        shared.changed.notify_waiters();
    }
}

#[objc::add_methods]
impl sc::stream::OutputImpl for Receiver {
    extern "C" fn impl_stream_did_output_sample_buf(
        &mut self,
        _cmd: Option<&objc::Sel>,
        _stream: &sc::Stream,
        sample: &mut cm::SampleBuf,
        kind: sc::OutputType,
    ) {
        if kind != sc::OutputType::Screen {
            return;
        }
        let shared = self.inner();
        if !shared.enabled.load(Ordering::Acquire) {
            return;
        }
        let status = sample
            .attaches(false)
            .and_then(|a| a.iter().next())
            .and_then(|a| a.get(sc::FrameInfo::status().as_cf()))
            .and_then(|value| value.try_as_number())
            .and_then(|n| n.to_i64());
        let pixels = if status == Some(sc::FrameStatus::Complete as i64) {
            sample.image_buf()
        } else {
            None
        };
        #[cfg(feature = "screenshot-benchmark")]
        let benchmark_id = {
            shared.benchmark.callbacks.fetch_add(1, Ordering::Relaxed);
            pixels.map(|_| {
                shared
                    .benchmark
                    .native_arrivals
                    .fetch_add(1, Ordering::Relaxed)
                    + 1
            })
        };
        // Never block the OS callback or convert/copy pixels here. A busy
        // reader may miss a preview update; accepted screenshots are saved by
        // the existing writer, independently of this replaceable native latch.
        let Ok(mut state) = shared.state.try_lock() else {
            return;
        };
        if !shared.enabled.load(Ordering::Acquire) {
            return;
        }
        // Preserve SCK's timestamp even for idle callbacks: it may repeat an
        // older image time and cannot be replaced with callback-arrival time.
        let frame = pixels.map(|pixels| {
            #[cfg(feature = "screenshot-benchmark")]
            {
                shared
                    .benchmark
                    .native_buffer_publications
                    .fetch_add(1, Ordering::Relaxed);
                NativeFrame(pixels.retained(), benchmark_id.unwrap())
            }
            #[cfg(not(feature = "screenshot-benchmark"))]
            NativeFrame::new(pixels.retained())
        });
        state.observe(status, frame, sample.pts());
        shared.sequence.fetch_add(1, Ordering::Release);
        drop(state);
        shared.changed.notify_waiters();
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Key {
    pub width: usize,
    pub height: usize,
    pub fps: u32,
}

/// Geometry belongs to the stream generation that captured the pixels.
#[derive(Clone, Copy, PartialEq)]
pub(super) struct DisplayGeometry {
    pub bounds: cg::Rect,
    pub key: Key,
    pub capture_max_width: u32,
}

pub(super) struct NativeStream {
    pub geometry: DisplayGeometry,
    /// Windows this generation's filter omits, sorted. A filter is never
    /// updated in place, so every frame of this stream was captured without them.
    pub omitted: Vec<(u32, i32)>,
    /// The permission grant this stream started under.
    grant: std::sync::OnceLock<crate::capture_access::Grant>,
    stream: arc::R<sc::Stream>,
    output: arc::R<Receiver>,
    queue: arc::R<dispatch::Queue>,
    shared: Arc<Shared>,
    clock_anchor: (cm::Time, chrono::DateTime<chrono::Utc>),
}

impl Drop for NativeStream {
    fn drop(&mut self) {
        self.shared.disable();
        // The receiver is both output and delegate. Retain it through native
        // stop completion, then fence the output queue before releasing it.
        // No thread waits for stop and no detached stop worker accumulates.
        if let Err(error) = self
            .stream
            .remove_stream_output(self.output.as_ref(), sc::OutputType::Screen)
        {
            tracing::warn!(error = ?error, "screenshot stream output removal failed");
        }
        let mut output = Some(self.output.retained());
        let queue = self.queue.retained();
        self.stream.stop_with_ch(move |error| {
            if let Some(error) = error {
                tracing::warn!(error = ?error, "screenshot stream stop failed");
            }
            if let Some(output) = output.take() {
                queue.async_once(move || drop(output));
            }
        });
    }
}

pub(super) async fn source(
    slot: &Arc<Slot>,
    filter: &sc::ContentFilter,
    geometry: DisplayGeometry,
    omitted: Vec<(u32, i32)>,
) -> Result<Arc<NativeStream>> {
    ensure!(slot.is_active(), "screenshot stream invalidated");
    // This is called by the scene producer, never by an event consumer. A new
    // native generation captures the whole display for its entire lifetime.
    let existing = slot
        .stream
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(native) = existing
        .as_ref()
        .filter(|s| s.geometry == geometry && s.omitted == omitted)
    {
        Ok(native.clone())
    } else {
        // A source that differs only in what it omits keeps running until its
        // replacement has started, so a failed or stalled omission change
        // leaves the working source in place.
        if !existing.is_some_and(|s| s.geometry == geometry) {
            let removed = slot.stream.lock().unwrap_or_else(|e| e.into_inner()).take();
            drop(removed);
        }
        let native = start(slot, filter, geometry, omitted, None).await?;
        let replaced = {
            let mut entry = slot.stream.lock().unwrap_or_else(|e| e.into_inner());
            ensure!(
                slot.is_active(),
                "screenshot stream invalidated during start"
            );
            entry.replace(native.clone())
        };
        drop(replaced);
        Ok(native)
    }
}

/// Install a started replacement only if `replacing` is still the live source
/// and the candidate omits exactly what the producer last asked for, before
/// the attempt's `deadline`. Otherwise a newer source, a newer request,
/// invalidation or the deadline won and it is dropped. The request lock is
/// held across the swap, so the producer cannot change the wanted set between
/// the check and the promotion.
pub(super) fn promote(
    slot: &Slot,
    candidate: Arc<NativeStream>,
    replacing: &Arc<NativeStream>,
    deadline: tokio::time::Instant,
) -> bool {
    let omitted = candidate.omitted.clone();
    swap_if_promotable(
        &slot.omit,
        &slot.stream,
        || slot.is_active(),
        &omitted,
        candidate,
        replacing,
        tokio::time::Instant::now,
        deadline,
    )
}

/// `promote` over any source type. `active` and `now` are read only while
/// both locks are held.
#[allow(clippy::too_many_arguments)]
fn swap_if_promotable<T>(
    request: &Mutex<OmitRequest>,
    entry: &Mutex<Option<Arc<T>>>,
    active: impl FnOnce() -> bool,
    candidate_omits: &[(u32, i32)],
    candidate: Arc<T>,
    replacing: &Arc<T>,
    now: impl FnOnce() -> tokio::time::Instant,
    deadline: tokio::time::Instant,
) -> bool {
    let request = request.lock().unwrap_or_else(|e| e.into_inner());
    let mut entry = entry.lock().unwrap_or_else(|e| e.into_inner());
    let promote = active()
        && may_promote(
            &request.wanted,
            candidate_omits,
            &entry,
            replacing,
            now(),
            deadline,
        );
    let replaced = promote.then(|| entry.replace(candidate.clone()));
    drop(entry);
    drop(request);
    drop(replaced);
    drop(candidate);
    promote
}

fn may_promote<T>(
    wanted: &[(u32, i32)],
    candidate_omits: &[(u32, i32)],
    live: &Option<Arc<T>>,
    replacing: &Arc<T>,
    now: tokio::time::Instant,
    deadline: tokio::time::Instant,
) -> bool {
    now < deadline
        && wanted == candidate_omits
        && live.as_ref().is_some_and(|l| Arc::ptr_eq(l, replacing))
}

/// The slot's stream lock, only while `live` is its source. Retirement,
/// invalidation and promotion all take this lock, so holding the guard keeps
/// `live` the live source until it is dropped. `active` is read only once the
/// lock is held: `close` clears activity and then takes this lock, so an
/// invalidation is either seen here or waits for the dispatch to finish.
fn live_guard<'a, T>(
    active: impl FnOnce() -> bool,
    entry: &'a Mutex<Option<Arc<T>>>,
    live: &Arc<T>,
) -> Option<std::sync::MutexGuard<'a, Option<Arc<T>>>> {
    let guard = entry.lock().unwrap_or_else(|e| e.into_inner());
    (guard.as_ref().is_some_and(|c| Arc::ptr_eq(c, live)) && active()).then_some(guard)
}

/// Take the live source only if it is still `native`, under one lock, so a
/// stream that was already replaced cannot remove its successor.
fn take_if_live<T>(entry: &mut Option<Arc<T>>, native: &Arc<T>) -> Option<Arc<T>> {
    if entry.as_ref().is_some_and(|live| Arc::ptr_eq(live, native)) {
        entry.take()
    } else {
        None
    }
}

/// Create and start a native stream without installing it in the slot.
pub(super) async fn start(
    slot: &Arc<Slot>,
    filter: &sc::ContentFilter,
    geometry: DisplayGeometry,
    omitted: Vec<(u32, i32)>,
    // The live source this optional start would replace. Its start does not
    // hold capture admission until native completion.
    replacing: Option<&Arc<NativeStream>>,
) -> Result<Arc<NativeStream>> {
    let key = geometry.key;
    ensure!(slot.is_active(), "screenshot stream invalidated");
    {
        // Visual probes previously owned a second 2fps producer. They read
        // this source while it is active, so retire that legacy handle here.
        // HD owns a separate stream and is unaffected by this API.
        sck_rs::invalidate_monitor_stream(slot.id);
        let shared = Arc::new(Shared {
            enabled: AtomicBool::new(true),
            state: Mutex::new(State::default()),
            sequence: slot.sequence.clone(),
            #[cfg(feature = "screenshot-benchmark")]
            benchmark: slot.benchmark.clone(),
            changed: Notify::new(),
        });
        let output = Receiver::with(shared.clone());
        let queue = dispatch::Queue::serial_with_ar_pool();
        let mut cfg = sc::StreamCfg::new();
        cfg.set_width(key.width);
        cfg.set_height(key.height);
        cfg.set_pixel_format(cv::PixelFormat::_32_BGRA);
        cfg.set_shows_cursor(false);
        cfg.set_scales_to_fit(true);
        cfg.set_minimum_frame_interval(cm::Time::new(1, native_fps(&key)?));
        if cidre::api::macos_available("15.0") {
            cfg.set_show_mouse_clicks(false);
        }
        let stream = sc::Stream::with_delegate(filter, &cfg, output.as_ref());
        let native = Arc::new(NativeStream {
            geometry,
            omitted,
            grant: std::sync::OnceLock::new(),
            stream,
            output,
            queue,
            shared,
            clock_anchor: (cm::Clock::host_time_clock().time(), chrono::Utc::now()),
        });
        native
            .stream
            .add_stream_output(
                native.output.as_ref(),
                sc::OutputType::Screen,
                Some(&native.queue),
            )
            .map_err(|e| anyhow!("screenshot stream add output: {e:?}"))?;
        let grant = match replacing {
            None => crate::capture_access::start(&native.stream).await,
            Some(live) => {
                let grant = live
                    .grant
                    .get()
                    .ok_or_else(|| anyhow!("live screenshot stream has no grant"))?;
                crate::capture_access::start_replacement(
                    &native.stream,
                    grant,
                    || live_guard(|| slot.is_active(), &slot.stream, live),
                    &slot.replacement_start,
                    native.clone(),
                )
                .await
            }
        }
        .map_err(|e| anyhow!("screenshot stream start: {e:?}"))?;
        let _ = native.grant.set(grant);
        tracing::info!(
            monitor_id = slot.id,
            generation = slot.screenshot_generation,
            width = native.geometry.key.width,
            height = native.geometry.key.height,
            fps = native.geometry.key.fps,
            capture_scope = "display",
            omitted_windows = native.omitted.len(),
            redaction_stage = "after_capture",
            legacy_preview_active = sck_rs::monitor_frame_seq(slot.id).is_some(),
            "persistent whole-display screenshot stream started"
        );
        Ok(native)
    }
}

/// The slot's live source, whatever its filter. Never starts one.
pub(super) fn current(slot: &Slot) -> Option<Arc<NativeStream>> {
    slot.stream
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Read only a current Streaming session. An absent or retired session
/// is resolved by the producer on its setup path.
pub(super) fn active_streaming_source(slot: &Slot) -> Option<Arc<NativeStream>> {
    if !slot.is_active() {
        return None;
    }
    slot.stream
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .filter(|native| {
            // Streaming mode masks its own scene over the full display.
            native.omitted.is_empty()
                && native.geometry.key.fps == frame_rate()
                && native.geometry.capture_max_width == crate::monitor::sck_capture_max_width()
        })
        .cloned()
}

pub(super) async fn frame(
    slot: &Arc<Slot>,
    native: &Arc<NativeStream>,
) -> Result<(NativeFrame, chrono::DateTime<chrono::Utc>, bool)> {
    let previous_revision = native
        .shared
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .revision;
    // Producer preparation brackets a new callback with its scene observations.
    // Events never wait for this revision: they select the prepared-frame cache.
    // The stream owns only its display filter; each prepared frame owns its
    // redaction scene. Native PTS is alignment metadata only.
    // The producer validates the scene before publishing pixels with its plan.
    // A fixed clock anchor also keeps a repeated native PTS identical across
    // cache reads; selecting the frame again cannot give it a new timestamp.
    loop {
        let changed = native.shared.changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        let cancelled = slot.cancelled.notified();
        tokio::pin!(cancelled);
        cancelled.as_mut().enable();
        ensure!(
            slot.is_active() && native.shared.enabled.load(Ordering::Acquire),
            "screenshot stream invalidated"
        );
        let observed = {
            let state = native
                .shared
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(error) = &state.error {
                let error = error.clone();
                drop(state);
                // Neither a not-yet-promoted replacement nor a replaced old
                // source may retire the live one.
                let removed = take_if_live(
                    &mut slot.stream.lock().unwrap_or_else(|e| e.into_inner()),
                    native,
                );
                if let Some(removed) = removed {
                    removed.shared.disable();
                    drop(removed);
                }
                return Err(anyhow!("screenshot stream stopped: {error}"));
            }
            if state.revision != previous_revision {
                state.image()
            } else {
                None
            }
        };
        if let Some((frame, pts, received_at)) = observed {
            let captured_at = pts
                .and_then(|pts| wall_timestamp(pts, native.clock_anchor.0, native.clock_anchor.1));
            // Missing timing metadata affects alignment quality, never capture
            // permission. Preserve this callback's estimate with an explicit
            // non-native flag instead of withholding its usable pixels.
            return Ok((
                frame,
                captured_at.unwrap_or(received_at),
                captured_at.is_some(),
            ));
        }
        tokio::select! {
            _ = &mut changed => {},
            _ = &mut cancelled => {},
        }
    }
}

/// SCK reports presentation time, which can be slightly ahead of its callback
/// (observed in the VM). Preserve that signed offset instead of discarding a
/// valid frame or relabelling its time. Invalid metadata uses an explicitly
/// non-native callback-time estimate; it never switches capture mechanisms.
pub(super) fn wall_timestamp(
    pts: cm::Time,
    host_now: cm::Time,
    utc_now: chrono::DateTime<chrono::Utc>,
) -> Option<chrono::DateTime<chrono::Utc>> {
    if !pts.is_valid() {
        return None;
    }
    let age = host_now.as_secs() - pts.as_secs();
    if !age.is_finite() {
        return None;
    }
    let offset = std::time::Duration::try_from_secs_f64(age.abs()).ok()?;
    let offset = chrono::Duration::from_std(offset).ok()?;
    if age >= 0.0 {
        utc_now.checked_sub_signed(offset)
    } else {
        utc_now.checked_add_signed(offset)
    }
}

fn native_fps(key: &Key) -> Result<i32> {
    let fps = i32::try_from(key.fps)
        .map_err(|_| anyhow!("screenshot rate exceeds native CMTime timescale"))?;
    ensure!(fps > 0, "screenshot rate must be positive");
    Ok(fps)
}

pub(super) fn frame_rate() -> u32 {
    crate::screenshot_rate::current()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_source_error_after_promotion_keeps_the_new_source() {
        let (old, new) = (Arc::new(1), Arc::new(2));
        let mut live = Some(old.clone());
        let (now, later) = in_time();
        assert!(may_promote(&[(1, 2)], &[(1, 2)], &live, &old, now, later));
        live = Some(new.clone());
        // The replaced stream reports its error only now.
        assert!(take_if_live(&mut live, &old).is_none());
        assert!(live.as_ref().is_some_and(|l| Arc::ptr_eq(l, &new)));
        // The live source's own error still retires it.
        assert!(take_if_live(&mut live, &new).is_some());
        assert!(live.is_none());
    }

    #[test]
    fn replacement_dispatch_is_serialized_with_retirement() {
        let live = Arc::new(());
        let entry = Mutex::new(Some(live.clone()));
        let guard = live_guard(|| true, &entry, &live).unwrap();
        // Retirement (take_if_live under the slot lock) waits for dispatch.
        assert!(entry.try_lock().is_err());
        drop(guard);
        assert!(take_if_live(&mut entry.lock().unwrap(), &live).is_some());
        // Retired or invalidated before dispatch: no guard, no start.
        assert!(live_guard(|| true, &entry, &live).is_none());
        let entry = Mutex::new(Some(live.clone()));
        assert!(live_guard(|| false, &entry, &live).is_none());
    }

    #[test]
    fn activity_cleared_while_dispatch_waits_for_the_lock_is_seen() {
        let slot = Arc::new(Slot::new(
            7,
            crate::stream_invalidation::screenshot_generation(),
        ));
        let live = Arc::new(());
        let entry = Arc::new(Mutex::new(Some(live.clone())));
        // Retirement holds the stream lock while dispatch is being decided.
        let held = entry.lock().unwrap();
        let dispatch = {
            let (slot, entry, live) = (slot.clone(), entry.clone(), live.clone());
            std::thread::spawn(move || {
                live_guard(
                    || {
                        // Activity is read only while dispatch holds the lock.
                        assert!(entry.try_lock().is_err());
                        slot.is_active()
                    },
                    &entry,
                    &live,
                )
                .is_some()
            })
        };
        // `close` clears activity outside the lock, while dispatch waits.
        slot.active.store(false, Ordering::Release);
        drop(held);
        assert!(!dispatch.join().unwrap(), "invalidated slot was dispatched");
    }

    #[test]
    fn guard_reads_activity_only_while_it_holds_the_lock() {
        let slot = Slot::new(7, crate::stream_invalidation::screenshot_generation());
        let live = Arc::new(());
        // Unlocked, and no other thread: only live_guard can hold the lock.
        let entry = Mutex::new(Some(live.clone()));
        let reads = std::cell::Cell::new(0);
        let active = || {
            reads.set(reads.get() + 1);
            assert!(entry.try_lock().is_err(), "activity read before the lock");
            slot.is_active()
        };
        assert!(live_guard(active, &entry, &live).is_some());
        slot.active.store(false, Ordering::Release);
        assert!(live_guard(active, &entry, &live).is_none());
        assert_eq!(reads.get(), 2);
    }

    #[test]
    fn candidate_is_not_promoted_after_its_deadline() {
        let request = Mutex::new(OmitRequest {
            wanted: vec![(1, 2)],
            ..Default::default()
        });
        let (live, candidate) = (Arc::new(1), Arc::new(2));
        let entry = Mutex::new(Some(live.clone()));
        let deadline = tokio::time::Instant::now();
        // The clock is read under both slot locks, after they were waited for.
        let clock = |at: tokio::time::Instant| {
            let (request, entry) = (&request, &entry);
            move || {
                assert!(request.try_lock().is_err() && entry.try_lock().is_err());
                at
            }
        };
        let swap = |at| {
            swap_if_promotable(
                &request,
                &entry,
                || true,
                &[(1, 2)],
                candidate.clone(),
                &live,
                clock(at),
                deadline,
            )
        };
        // Expired: dropped, and the live source stays installed.
        assert!(!swap(deadline));
        assert!(!swap(deadline + std::time::Duration::from_secs(1)));
        assert!(entry
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|l| Arc::ptr_eq(l, &live)));
        // In time: the same candidate replaces it.
        assert!(swap(deadline - std::time::Duration::from_millis(1)));
        assert!(entry
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|l| Arc::ptr_eq(l, &candidate)));

        let live = Arc::new(());
        let entry = Some(live.clone());
        let (now, later) = in_time();
        assert!(may_promote(&[(1, 2)], &[(1, 2)], &entry, &live, now, later));
        // The first poll after the deadline must not promote it.
        assert!(!may_promote(
            &[(1, 2)],
            &[(1, 2)],
            &entry,
            &live,
            later,
            later
        ));
        assert!(!may_promote(
            &[(1, 2)],
            &[(1, 2)],
            &entry,
            &live,
            later,
            now
        ));
    }

    fn in_time() -> (tokio::time::Instant, tokio::time::Instant) {
        let now = tokio::time::Instant::now();
        (now, now + std::time::Duration::from_secs(10))
    }

    #[test]
    fn candidate_superseded_during_startup_is_not_promoted() {
        let live = Arc::new(());
        let entry = Some(live.clone());
        let (now, later) = in_time();
        // The producer now wants a different set than the candidate omits.
        assert!(!may_promote(
            &[(3, 2)],
            &[(1, 2), (3, 2)],
            &entry,
            &live,
            now,
            later
        ));
        // Another source replaced the one this candidate was started for.
        assert!(!may_promote(
            &[(1, 2)],
            &[(1, 2)],
            &entry,
            &Arc::new(()),
            now,
            later
        ));
        assert!(may_promote(&[(1, 2)], &[(1, 2)], &entry, &live, now, later));
    }

    fn pixels() -> NativeFrame {
        NativeFrame::new(cv::PixelBuf::new(2, 2, cv::PixelFormat::_32_BGRA, None).unwrap())
    }

    #[test]
    fn deferred_invalidation_preserves_new_slots_on_other_monitors() {
        let generation = crate::stream_invalidation::screenshot_generation();
        let stale = Arc::new(Slot::new(u32::MAX - 100, generation.wrapping_sub(1)));
        SLOTS.lock().unwrap().insert(stale.id, stale.clone());
        let fresh = slot(u32::MAX - 101);

        assert!(!stale.is_active());
        invalidate_stale();
        assert!(!stale.active.load(Ordering::Acquire));
        assert!(existing_slot(stale.id).is_none());
        assert!(fresh.is_active());
        assert!(Arc::ptr_eq(&fresh, &slot(fresh.id)));
        invalidate(fresh.id);
    }

    #[test]
    fn an_earlier_screenshot_generation_cannot_keep_its_screenshot_slot() {
        let id = u32::MAX - 102;
        let generation = crate::stream_invalidation::screenshot_generation();
        let stale = Arc::new(Slot::new(id, generation.wrapping_sub(1)));
        SLOTS.lock().unwrap().insert(id, stale.clone());

        assert!(!stale.is_active());
        let replacement = slot(id);
        assert!(!Arc::ptr_eq(&stale, &replacement));
        assert!(!stale.active.load(Ordering::Acquire));
        assert!(replacement.is_active());
        invalidate(id);
    }

    #[test]
    fn presentation_time_never_gates_an_owned_cached_frame() {
        let mut state = State::default();
        for pts in [cm::Time::new(10, 1), cm::Time::new(30, 1)] {
            state.observe(Some(sc::FrameStatus::Complete as i64), Some(pixels()), pts);
            assert_eq!(state.image().unwrap().1, Some(pts));
        }
    }

    #[test]
    fn missing_native_timestamp_never_withholds_usable_pixels_or_retimes_them_on_read() {
        let mut state = State::default();
        state.observe(
            Some(sc::FrameStatus::Complete as i64),
            Some(pixels()),
            cm::Time::invalid(),
        );
        let (_, pts, received_at) = state.image().unwrap();
        assert!(pts.is_none());
        assert_eq!(state.image().unwrap().2, received_at);
        state.observe(
            Some(sc::FrameStatus::Idle as i64),
            None,
            cm::Time::invalid(),
        );
        assert_eq!(state.image().unwrap().2, received_at);
    }

    #[test]
    fn idle_preserves_pixels_and_the_native_image_time_but_stopped_samples_clear_them() {
        let mut state = State::default();
        state.observe(
            Some(sc::FrameStatus::Idle as i64),
            None,
            cm::Time::new(10, 1),
        );
        assert!(state.image().is_none());
        state.observe(
            Some(sc::FrameStatus::Complete as i64),
            Some(pixels()),
            cm::Time::new(10, 1),
        );
        state.observe(
            Some(sc::FrameStatus::Idle as i64),
            None,
            cm::Time::new(10, 1),
        );
        assert_eq!(state.image().unwrap().1, Some(cm::Time::new(10, 1)));
        for status in [
            None,
            Some(sc::FrameStatus::Blank as i64),
            Some(sc::FrameStatus::Suspended as i64),
            Some(sc::FrameStatus::Stopped as i64),
        ] {
            state.observe(status, None, cm::Time::new(13, 1));
            state.observe(
                Some(sc::FrameStatus::Idle as i64),
                None,
                cm::Time::new(14, 1),
            );
            assert!(state.image().is_none());
        }
    }

    #[test]
    fn presentation_time_preserves_past_present_and_future_offsets() {
        let now = chrono::Utc::now();
        let host = cm::Time::new(10_000, 1000);
        for milliseconds in [-5, 0, 5] {
            assert_eq!(
                wall_timestamp(cm::Time::new(10_000 + milliseconds, 1000), host, now),
                Some(now + chrono::Duration::milliseconds(milliseconds)),
            );
        }
    }

    #[test]
    fn recording_owner_follows_source_recreation_and_stops_its_producer() {
        let id = 4_000_010_001;
        let owner = own_source(id);
        let first = slot(id);
        invalidate(id);
        let recreated = slot(id);
        assert!(!first.is_active());
        assert!(recreated.is_active());
        drop(owner);
        assert!(!recreated.is_active());
        assert!(existing_slot(id).is_none());
    }

    #[test]
    fn exiting_old_recording_task_does_not_stop_the_replacement_owner() {
        let id = 4_000_010_002;
        let first_owner = own_source(id);
        let first = slot(id);
        let replacement_owner = own_source(id);
        let replacement = slot(id);
        assert!(!first.is_active());
        drop(first_owner);
        assert!(replacement.is_active());
        drop(replacement_owner);
        assert!(!replacement.is_active());
    }

    #[tokio::test]
    async fn pause_wakes_waiters_without_closing_a_replacement() {
        let id = 4_000_000_001;
        let first = slot(id);
        let cancelled = first.cancelled.notified();
        tokio::pin!(cancelled);
        cancelled.as_mut().enable();
        invalidate(id);
        let replacement = slot(id);
        cancelled.await;
        assert!(!first.is_active());
        assert!(replacement.is_active());
        invalidate(id);
    }

    #[test]
    fn monitor_shutdown_does_not_invalidate_another_monitor() {
        let first = slot(4_000_000_002);
        let second = slot(4_000_000_003);
        invalidate(4_000_000_002);
        assert!(!first.active.load(Ordering::Acquire));
        assert!(second.active.load(Ordering::Acquire));
        invalidate(4_000_000_003);
    }

    #[test]
    fn invalid_rate_preserves_the_admitted_stream_and_current_preference() {
        let id = 4_000_000_004;
        let live = slot(id);
        let previous = frame_rate();
        for invalid in [0, i32::MAX as u32 + 1] {
            assert!(crate::screenshot_rate::set(invalid).is_err());
            assert_eq!(frame_rate(), previous);
            assert!(live.active.load(Ordering::Acquire));
            assert!(Arc::ptr_eq(&slot(id), &live));
        }
        invalidate(id);
    }
}
