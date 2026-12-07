//! ScreenCast portal capture, opened on demand.
//!
//! A capture opens a portal session, connects a PipeWire stream to each
//! output the portal grants, and keeps the latest frame per stream. Nothing
//! is held while Vernier is idle: [`OnDemandCapture`] opens the session on
//! the first frame request and closes it once no frame has been requested
//! for [`IDLE_TIMEOUT`]. A session held for the daemon's whole lifetime
//! makes the desktop report a screen share that never ends, and its cached
//! frame goes stale as soon as the stream stops delivering.
//!
//! Persists the portal restore token to
//! `$XDG_CONFIG_HOME/vernier/screencast.token` so only the first capture
//! ever prompts the user.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ashpd::desktop::screencast::{
    CursorMode, OpenPipeWireRemoteOptions, Screencast, SelectSourcesOptions, SourceType,
    StartCastOptions, Stream as PortalStream,
};
use ashpd::desktop::{PersistMode, Session};
use ashpd::enumflags2::BitFlags;

use pipewire as pw;
use pw::spa::param::ParamType;
use pw::spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use pw::spa::param::format_utils;
use pw::spa::param::video::{VideoFormat, VideoInfoRaw};
use pw::spa::pod::serialize::PodSerializer;
use pw::spa::pod::{Pod, Value};
use pw::spa::utils::{Fraction, Rectangle, SpaTypes};
use pw::stream::StreamFlags;

use crate::{PlatformError, Result};

/// How long a session may go without a frame request before it is closed.
/// A live capture loop polls many times a second, so this only elapses once
/// capturing has actually stopped.
const IDLE_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a newly opened session may take to deliver its first frame.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(3);

/// Bound on the portal's `Close` call, so teardown can't hang on a portal
/// that has stopped answering.
const SESSION_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
struct StreamInfo {
    node_id: u32,
    position: Option<(i32, i32)>,
    size: Option<(i32, i32)>,
    stream_id: Option<String>,
}

/// What tells one output's stream apart from another's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OutputMatch {
    /// The output's top-left corner in the compositor's layout.
    pub position: (i32, i32),
    /// The output's size in physical pixels, which is the size of a frame
    /// of it.
    pub pixels: (u32, u32),
    /// Whether another connected output has the same pixel size.
    pub size_is_shared: bool,
}

/// The streams that may show `output`, most likely first. Empty when none
/// can be trusted to.
///
/// A frame's size is checked against the output separately, so this only
/// has to settle what the size cannot. Stream positions do that when the
/// portal reports a different one for each stream. A lone stream's position
/// proves nothing (xdg-desktop-portal-hyprland reports `(0, 0)` for every
/// output), so a lone stream is trusted only when the output's size is
/// unique among the connected outputs.
fn streams_for<'a>(streams: &'a [StreamInfo], output: &OutputMatch) -> Vec<&'a StreamInfo> {
    let positions: Vec<(i32, i32)> = streams.iter().filter_map(|s| s.position).collect();
    let positions_differ = streams.len() > 1
        && positions.len() == streams.len()
        && positions
            .iter()
            .enumerate()
            .all(|(index, position)| !positions[..index].contains(position));
    if positions_differ {
        return streams
            .iter()
            .filter(|stream| stream.position == Some(output.position))
            .collect();
    }
    if output.size_is_shared {
        return Vec::new();
    }
    streams.iter().collect()
}

struct SessionState {
    streams: Vec<StreamInfo>,
    pipewire_fd: OwnedFd,
    restore_token: Option<String>,
}

/// One captured frame as the PipeWire stream most recently produced it.
/// Pixel layout depends on `format` (typically BGRx/BGRA on Hyprland).
#[derive(Debug, Clone)]
pub(crate) struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: VideoFormat,
    pub pixels: Vec<u8>,
}

/// Select the newest item from a FIFO drain and report how many older items
/// were discarded. Keeping the full vector alive until selection is complete
/// matters for PipeWire: returning an old input buffer while still draining
/// can let the producer refill it and keep the drain loop running indefinitely.
fn take_fifo_newest<T>(mut ready: Vec<T>) -> Option<(T, usize)> {
    let discarded = ready.len().saturating_sub(1);
    ready.pop().map(|newest| (newest, discarded))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A lazily created value that is dropped once it has gone unused for
/// `idle`. Creation, use and the idle drop are serialized, so at most one
/// value is live at a time.
struct IdleResource<T> {
    slot: Arc<Mutex<IdleSlot<T>>>,
    idle: Duration,
}

struct IdleSlot<T> {
    value: Option<T>,
    last_used: Instant,
    /// Counts created values, so a reaper never drops a successor of the
    /// value it was started for.
    generation: u64,
}

impl<T: Send + 'static> IdleResource<T> {
    fn new(idle: Duration) -> Self {
        Self {
            slot: Arc::new(Mutex::new(IdleSlot {
                value: None,
                last_used: Instant::now(),
                generation: 0,
            })),
            idle,
        }
    }

    /// Run `use_value` on the value, creating it with `create` first when
    /// none is live. An error from `use_value` discards the value, so the
    /// next call starts from a fresh one instead of reusing a broken one.
    fn with<R>(
        &self,
        create: impl FnOnce() -> Result<T>,
        use_value: impl FnOnce(&T) -> Result<R>,
    ) -> Result<R> {
        let mut slot = lock(&self.slot);
        let value = match slot.value.take() {
            Some(value) => value,
            None => {
                let value = create()?;
                slot.generation += 1;
                let reaper = thread::Builder::new().name("vernier-idle-reaper".into());
                let (weak, generation, idle) =
                    (Arc::downgrade(&self.slot), slot.generation, self.idle);
                if let Err(e) = reaper.spawn(move || reap_when_idle(weak, generation, idle)) {
                    // Without a reaper the value would never be released.
                    drop(slot);
                    return Err(PlatformError::Other(anyhow::anyhow!(
                        "spawn idle reaper: {e}"
                    )));
                }
                value
            }
        };
        let result = use_value(&value);
        slot.last_used = Instant::now();
        if result.is_ok() {
            slot.value = Some(value);
        } else {
            // Dropping the value may block on its teardown; don't make
            // other callers wait behind the lock for that.
            drop(slot);
            drop(value);
        }
        result
    }
}

/// Drop generation `generation`'s value once it has been unused for `idle`.
/// Holds the slot only weakly, so it never keeps an abandoned value alive.
fn reap_when_idle<T>(weak: Weak<Mutex<IdleSlot<T>>>, generation: u64, idle: Duration) {
    loop {
        let Some(shared) = weak.upgrade() else {
            return;
        };
        let mut slot = lock(&shared);
        if slot.generation != generation || slot.value.is_none() {
            return;
        }
        let remaining = idle.saturating_sub(slot.last_used.elapsed());
        if remaining.is_zero() {
            let expired = slot.value.take();
            // As in `with`: tear down outside the lock.
            drop(slot);
            drop(expired);
            return;
        }
        drop(slot);
        drop(shared);
        thread::sleep(remaining);
    }
}

/// Latest frame per stream node, with a signal for callers waiting on the
/// first frame of a newly opened session.
#[derive(Default)]
struct FrameStore {
    frames: Mutex<HashMap<u32, CapturedFrame>>,
    arrived: Condvar,
}

impl FrameStore {
    fn publish(&self, node_id: u32, frame: CapturedFrame) {
        lock(&self.frames).insert(node_id, frame);
        self.arrived.notify_all();
    }

    /// The newest frame from `node_id`, waiting up to `timeout` for one if
    /// the stream hasn't produced any yet.
    fn latest(&self, node_id: u32, timeout: Duration) -> Option<CapturedFrame> {
        let (frames, _) = self
            .arrived
            .wait_timeout_while(lock(&self.frames), timeout, |frames| {
                !frames.contains_key(&node_id)
            })
            .unwrap_or_else(PoisonError::into_inner);
        frames.get(&node_id).cloned()
    }
}

/// Screen capture through the ScreenCast portal that holds a session only
/// while frames are being requested.
pub(crate) struct OnDemandCapture {
    session: IdleResource<CaptureService>,
}

impl OnDemandCapture {
    pub fn new() -> Self {
        Self {
            session: IdleResource::new(IDLE_TIMEOUT),
        }
    }

    /// The newest frame of the captured output. Opens a session first when
    /// none is live, which blocks for the portal handshake and the first
    /// frame — and, the first time ever, for the user's consent.
    pub fn latest_frame(&self) -> Result<CapturedFrame> {
        self.session.with(CaptureService::open, |service| {
            // First-stream mapping: portal-side stream order matches the
            // monitor order the user picked in the consent dialog.
            // Multi-monitor proper mapping is a milestone-3 refinement.
            let stream = service.streams.first().ok_or_else(|| {
                PlatformError::Other(anyhow::anyhow!("screencast has no streams"))
            })?;
            service
                .frames
                .latest(stream.node_id, FIRST_FRAME_TIMEOUT)
                .ok_or_else(|| {
                    PlatformError::Other(anyhow::anyhow!(
                        "screencast delivered no frame within {FIRST_FRAME_TIMEOUT:?}"
                    ))
                })
        })
    }

    /// The newest frame of one particular output, for when more than one is
    /// connected. `Ok(None)` means the screen share does not cover that
    /// output, or cannot be shown to: the user may have granted a different
    /// one. The caller then captures the output another way, because a
    /// frame of the wrong screen would be measured as if it were the right
    /// one.
    pub fn latest_frame_of(&self, output: OutputMatch) -> Result<Option<CapturedFrame>> {
        self.session.with(CaptureService::open, |service| {
            for stream in streams_for(&service.streams, &output) {
                let Some(frame) = service.frames.latest(stream.node_id, FIRST_FRAME_TIMEOUT) else {
                    continue;
                };
                if (frame.width, frame.height) == output.pixels {
                    return Ok(Some(frame));
                }
            }
            Ok(None)
        })
    }
}

/// One live capture: a portal session plus the PipeWire loop reading its
/// streams on a background thread. Dropping it stops the loop and closes
/// the session.
struct CaptureService {
    streams: Vec<StreamInfo>,
    frames: Arc<FrameStore>,
    pipewire_quit: pw::channel::Sender<()>,
    pipewire_thread: Option<JoinHandle<()>>,
    // Dropped after `Drop::drop` has stopped the PipeWire loop: the streams
    // must be gone before the session that feeds them is closed.
    _portal: PortalSession,
}

impl CaptureService {
    /// Open a portal session and start streaming every output it grants.
    /// Returns once the PipeWire thread has connected its streams, or with
    /// the error that stopped it.
    fn open() -> Result<Self> {
        let (portal, state) = PortalSession::open()?;
        log::info!(
            "screencast: portal session ready — {} stream(s)",
            state.streams.len()
        );
        for s in &state.streams {
            log::info!(
                "  stream node_id={} pos={:?} size={:?} id={:?}",
                s.node_id,
                s.position,
                s.size,
                s.stream_id
            );
        }

        let frames = Arc::new(FrameStore::default());
        let (pipewire_quit, quit_rx) = pw::channel::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);
        let pipewire_thread = thread::Builder::new()
            .name("vernier-pipewire".into())
            .spawn({
                let streams = state.streams.clone();
                let frames = frames.clone();
                let fd = state.pipewire_fd;
                move || {
                    if let Err(e) = run_pipewire(fd, streams, frames, quit_rx, &ready_tx) {
                        let _ = ready_tx.send(Err(e));
                    }
                }
            })
            .map_err(|e| PlatformError::Other(anyhow::anyhow!("spawn pipewire thread: {e}")))?;

        // Built before the ready check so an init failure is torn down by
        // `Drop` like any other service.
        let service = Self {
            streams: state.streams,
            frames,
            pipewire_quit,
            pipewire_thread: Some(pipewire_thread),
            _portal: portal,
        };
        ready_rx
            .recv()
            .map_err(|_| PlatformError::Other(anyhow::anyhow!("pipewire init failed")))??;
        Ok(service)
    }
}

impl Drop for CaptureService {
    fn drop(&mut self) {
        // A send error means the loop has already gone away.
        let _ = self.pipewire_quit.send(());
        if let Some(thread) = self.pipewire_thread.take() {
            let _ = thread.join();
        }
    }
}

struct StreamUserData {
    node_id: u32,
    format: VideoInfoRaw,
    frames: Arc<FrameStore>,
    frame_count: u64,
    process_calls: u64,
}

fn run_pipewire(
    fd: OwnedFd,
    streams_meta: Vec<StreamInfo>,
    frames: Arc<FrameStore>,
    quit_rx: pw::channel::Receiver<()>,
    ready_tx: &SyncSender<Result<()>>,
) -> Result<()> {
    pw::init();

    let mainloop = pw::main_loop::MainLoopRc::new(None)
        .map_err(|e| PlatformError::Other(anyhow::anyhow!("pw mainloop: {e}")))?;
    let context = pw::context::ContextRc::new(&mainloop, None)
        .map_err(|e| PlatformError::Other(anyhow::anyhow!("pw context: {e}")))?;
    let core = context
        .connect_fd_rc(fd, None)
        .map_err(|e| PlatformError::Other(anyhow::anyhow!("pw connect_fd: {e}")))?;

    let _quit = quit_rx.attach(mainloop.loop_(), {
        let mainloop = mainloop.clone();
        move |()| mainloop.quit()
    });

    // Keep streams + listeners alive for the lifetime of the loop. Drop = unsubscribe.
    let mut keep_alive: Vec<(
        pw::stream::StreamRc,
        pw::stream::StreamListener<StreamUserData>,
    )> = Vec::new();
    for meta in &streams_meta {
        let (stream, listener) = create_stream(core.clone(), meta.node_id, frames.clone())?;
        keep_alive.push((stream, listener));
    }

    let _ = ready_tx.send(Ok(()));
    log::info!(
        "pipewire: main loop running with {} stream(s)",
        streams_meta.len()
    );

    mainloop.run();

    // Unhook each listener before destroying the stream it is hooked into.
    for (stream, listener) in keep_alive {
        drop(listener);
        drop(stream);
    }
    log::info!("pipewire: main loop stopped");
    Ok(())
}

fn create_stream(
    core: pw::core::CoreRc,
    node_id: u32,
    frames: Arc<FrameStore>,
) -> Result<(
    pw::stream::StreamRc,
    pw::stream::StreamListener<StreamUserData>,
)> {
    use pw::properties::properties;

    let props = properties! {
        *pw::keys::MEDIA_TYPE => "Video",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Screen",
    };
    let stream = pw::stream::StreamRc::new(core, "vernier-capture", props)
        .map_err(|e| PlatformError::Other(anyhow::anyhow!("pw stream new: {e}")))?;

    let user_data = StreamUserData {
        node_id,
        format: VideoInfoRaw::new(),
        frames,
        frame_count: 0,
        process_calls: 0,
    };

    let listener = stream
        .add_local_listener_with_user_data(user_data)
        .state_changed(move |_, _, old, new| {
            log::debug!("pw stream {node_id}: {old:?} -> {new:?}");
        })
        .param_changed(|_, ud, id, param| {
            let Some(param) = param else {
                return;
            };
            if id != ParamType::Format.as_raw() {
                return;
            }
            let (mt, ms) = match format_utils::parse_format(param) {
                Ok(v) => v,
                Err(e) => {
                    log::warn!("pw {} parse_format: {e:?}", ud.node_id);
                    return;
                }
            };
            if mt != MediaType::Video || ms != MediaSubtype::Raw {
                log::warn!("pw {} unsupported media: {mt:?}/{ms:?}", ud.node_id);
                return;
            }
            if let Err(e) = ud.format.parse(param) {
                log::warn!("pw {} VideoInfoRaw parse: {e:?}", ud.node_id);
                return;
            }
            let size = ud.format.size();
            let fr = ud.format.framerate();
            log::info!(
                "pw {}: format negotiated: {:?} {}x{} @ {}/{} fps",
                ud.node_id, ud.format.format(), size.width, size.height, fr.num, fr.denom,
            );
        })
        .process(|stream, ud| {
            ud.process_calls += 1;
            // The 6K capture buffer is ~85 MB, so copying queued frames one by
            // one can leave our cache several compositor frames behind. Drain
            // the finite input-buffer pool while retaining ownership of every
            // dequeued buffer, then copy only PipeWire's FIFO-newest frame.
            // `take_fifo_newest` drops/requeues the older buffers before the
            // expensive mmap + copy begins.
            let mut ready = Vec::new();
            while let Some(buffer) = stream.dequeue_buffer() {
                ready.push(buffer);
            }
            let Some((mut buffer, discarded)) = take_fifo_newest(ready) else {
                if ud.process_calls <= 3 {
                    log::debug!("pw {}: dequeue_buffer returned None", ud.node_id);
                }
                return;
            };
            if discarded > 0 && ud.process_calls <= 3 {
                log::debug!(
                    "pw {}: discarded {discarded} queued frame(s) before copying FIFO-newest",
                    ud.node_id
                );
            }
            let datas = buffer.datas_mut();
            let Some(data) = datas.iter_mut().next() else {
                if ud.process_calls <= 3 {
                    log::debug!("pw {}: no data slot", ud.node_id);
                }
                return;
            };
            let (size, stride, chunk_offset) = {
                let chunk = data.chunk();
                (
                    chunk.size() as usize,
                    chunk.stride() as u32,
                    chunk.offset() as usize,
                )
            };
            let dtype = data.type_();
            let dflags = data.flags();
            let dfd = data.fd();
            let dmaxsize = data.as_raw().maxsize as usize;
            let Some(slice) = data.data() else {
                if ud.process_calls <= 3 {
                    log::debug!(
                        "pw {}: data.data() None (likely DMA-BUF; size={} stride={})",
                        ud.node_id, size, stride
                    );
                }
                return;
            };
            if ud.process_calls == 1 {
                log::debug!(
                    "pw {}: first process: type={:?} flags={:?} fd={} size={} offset={} stride={} maxsize={}",
                    ud.node_id, dtype, dflags, dfd, size, chunk_offset, stride, dmaxsize
                );
            }
            // PipeWire's MAP_BUFFERS flag should mmap memfd buffers, but on
            // Hyprland we still get FLAGS=MAPPABLE without READABLE — meaning
            // we have to mmap the fd ourselves. Do that on every process call
            // for now; we'll cache the mapping per-buffer in a later milestone.
            let pixels = if dfd >= 0 && dmaxsize > 0 {
                let page = 4096;
                let mmap_len = (dmaxsize + page - 1) & !(page - 1);
                let ptr = unsafe {
                    libc::mmap(
                        std::ptr::null_mut(),
                        mmap_len,
                        libc::PROT_READ,
                        libc::MAP_PRIVATE,
                        dfd,
                        0,
                    )
                };
                if ptr == libc::MAP_FAILED {
                    let err = std::io::Error::last_os_error();
                    if ud.process_calls < 3 {
                        log::warn!("pw {}: mmap failed: {err}", ud.node_id);
                    }
                    return;
                }
                let end = chunk_offset.saturating_add(size).min(dmaxsize);
                let start = chunk_offset.min(end);
                let bytes =
                    unsafe { std::slice::from_raw_parts((ptr as *const u8).add(start), end - start) };
                let v = bytes.to_vec();
                unsafe {
                    libc::munmap(ptr, mmap_len);
                }
                v
            } else if dflags.contains(pw::spa::buffer::DataFlags::READABLE) && size > 0 {
                let end = chunk_offset.saturating_add(size).min(slice.len());
                let start = chunk_offset.min(end);
                slice[start..end].to_vec()
            } else {
                if ud.process_calls == 0 {
                    log::warn!(
                        "pw {}: cannot read frame (no fd, not readable)",
                        ud.node_id
                    );
                }
                return;
            };
            ud.frame_count += 1;
            let frame = CapturedFrame {
                width: ud.format.size().width,
                height: ud.format.size().height,
                stride,
                format: ud.format.format(),
                pixels,
            };
            if ud.frame_count == 1 {
                log::info!(
                    "pw {}: first frame {}x{} {} bytes, format {:?}",
                    ud.node_id, frame.width, frame.height, size, frame.format
                );
            }
            ud.frames.publish(ud.node_id, frame);
        })
        .register()
        .map_err(|e| PlatformError::Other(anyhow::anyhow!("register listener: {e}")))?;

    let format_bytes = build_format_pod()?;
    let buffers_bytes = build_buffers_pod()?;
    let format_pod = Pod::from_bytes(&format_bytes)
        .ok_or_else(|| PlatformError::Other(anyhow::anyhow!("format Pod::from_bytes")))?;
    let buffers_pod = Pod::from_bytes(&buffers_bytes)
        .ok_or_else(|| PlatformError::Other(anyhow::anyhow!("buffers Pod::from_bytes")))?;
    let mut params = [format_pod, buffers_pod];

    stream
        .connect(
            pw::spa::utils::Direction::Input,
            Some(node_id),
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .map_err(|e| PlatformError::Other(anyhow::anyhow!("pw stream connect: {e}")))?;

    Ok((stream, listener))
}

/// Restrict the stream to CPU-mappable buffers (memfd or anonymous memory).
/// Without this, Hyprland negotiates DMA-BUF, which our process callback
/// can't safely read via `data.data()`.
fn build_buffers_pod() -> Result<Vec<u8>> {
    use pw::spa::pod::{Object, Property, PropertyFlags};
    let mem_types = (1 << pw::spa::sys::SPA_DATA_MemPtr) | (1 << pw::spa::sys::SPA_DATA_MemFd);
    let prop = Property {
        key: pw::spa::sys::SPA_PARAM_BUFFERS_dataType,
        flags: PropertyFlags::empty(),
        value: Value::Int(mem_types),
    };
    let obj = Object {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: ParamType::Buffers.as_raw(),
        properties: vec![prop],
    };
    let bytes = PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(obj))
        .map_err(|e| PlatformError::Other(anyhow::anyhow!("serialize buffers pod: {e}")))?
        .0
        .into_inner();
    Ok(bytes)
}

fn build_format_pod() -> Result<Vec<u8>> {
    use pw::spa::pod::{object, property};
    let obj = object! {
        SpaTypes::ObjectParamFormat,
        ParamType::EnumFormat,
        property!(FormatProperties::MediaType, Id, MediaType::Video),
        property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        property!(
            FormatProperties::VideoFormat,
            Choice, Enum, Id,
            VideoFormat::BGRA,
            VideoFormat::BGRA, VideoFormat::RGBA, VideoFormat::BGRx, VideoFormat::RGBx,
            VideoFormat::xRGB, VideoFormat::xBGR,
        ),
        property!(
            FormatProperties::VideoSize,
            Choice, Range, Rectangle,
            Rectangle { width: 1920, height: 1080 },
            Rectangle { width: 1, height: 1 },
            Rectangle { width: 8192, height: 8192 }
        ),
        property!(
            FormatProperties::VideoFramerate,
            Choice, Range, Fraction,
            Fraction { num: 30, denom: 1 },
            Fraction { num: 0, denom: 1 },
            Fraction { num: 240, denom: 1 }
        ),
    };
    let bytes = PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(obj))
        .map_err(|e| PlatformError::Other(anyhow::anyhow!("serialize format pod: {e}")))?
        .0
        .into_inner();
    Ok(bytes)
}

/// The portal side of a capture: a thread that performs the handshake and
/// then keeps the session open until this handle is dropped.
struct PortalSession {
    close: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl PortalSession {
    /// Open a session and start the cast. Blocks the calling thread until
    /// the user consents (or denies); with a saved restore token there is
    /// no prompt. On success, persists the new restore token so the next
    /// session is silent too.
    fn open() -> Result<(Self, SessionState)> {
        let prev_token = load_token();
        log::info!(
            "screencast: opening portal session (restore_token: {})",
            if prev_token.is_some() { "yes" } else { "no" }
        );

        let (close_tx, close_rx) = tokio::sync::oneshot::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<SessionState>>(1);
        let thread = thread::Builder::new()
            .name("vernier-screencast".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(e) => {
                        let _ = ready_tx.send(Err(PlatformError::Other(anyhow::anyhow!(
                            "tokio runtime: {e}"
                        ))));
                        return;
                    }
                };
                runtime.block_on(run_session(prev_token, ready_tx, close_rx));
            })
            .map_err(|e| PlatformError::Other(anyhow::anyhow!("spawn screencast thread: {e}")))?;

        // From here an early return drops `session`, which waits for the
        // thread to close whatever it managed to open.
        let session = Self {
            close: Some(close_tx),
            thread: Some(thread),
        };
        let state = ready_rx.recv().map_err(|_| {
            PlatformError::Other(anyhow::anyhow!("screencast thread exited before opening"))
        })??;

        // Guard against empty strings so we don't blow away a previously
        // good token if xdph or ashpd hands back `Some("")` on a degenerate
        // path. `load_token()` already treats empty as None.
        if let Some(token) = state.restore_token.as_deref().filter(|t| !t.is_empty()) {
            if let Err(e) = save_token(token) {
                log::warn!("screencast: could not persist restore token: {e}");
            } else {
                log::info!(
                    "screencast: persisted restore token at {}",
                    token_path_display()
                );
            }
        }
        Ok((session, state))
    }
}

impl Drop for PortalSession {
    fn drop(&mut self) {
        // A send error means the thread has already finished.
        if let Some(close) = self.close.take() {
            let _ = close.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Open a portal session, report it through `ready_tx`, hold it until
/// `close_rx` fires, then close it.
async fn run_session(
    prev_token: Option<String>,
    ready_tx: SyncSender<Result<SessionState>>,
    close_rx: tokio::sync::oneshot::Receiver<()>,
) {
    let (proxy, session) = match create_session().await {
        Ok(created) => created,
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };

    match start_cast(&proxy, &session, prev_token).await {
        Ok(state) => {
            let _ = ready_tx.send(Ok(state));
            // Also resolves if the owning handle goes away without sending.
            let _ = close_rx.await;
        }
        Err(e) => {
            let _ = ready_tx.send(Err(e));
        }
    }

    // A cast that failed to start still left a session object on the
    // portal, so close in both cases.
    match tokio::time::timeout(SESSION_CLOSE_TIMEOUT, session.close()).await {
        Ok(Ok(())) => log::info!("screencast: portal session closed"),
        Ok(Err(e)) => log::warn!("screencast: closing portal session failed: {e}"),
        Err(_) => log::warn!("screencast: closing portal session timed out"),
    }
}

async fn create_session() -> Result<(Screencast, Session<Screencast>)> {
    // A connection of our own rather than ashpd's process-wide one: it is
    // driven by this thread's runtime for exactly as long as the session
    // lives, and dropping it ends the session even if `Close` fails.
    let connection =
        ashpd::zbus::Connection::session()
            .await
            .map_err(|e| PlatformError::Portal {
                reason: format!("connect to session bus: {e}"),
            })?;

    let proxy =
        Screencast::with_connection(connection)
            .await
            .map_err(|e| PlatformError::Portal {
                reason: format!("create screencast proxy: {e}"),
            })?;

    let session = proxy
        .create_session(Default::default())
        .await
        .map_err(|e| PlatformError::Portal {
            reason: format!("create session: {e}"),
        })?;

    Ok((proxy, session))
}

async fn start_cast(
    proxy: &Screencast,
    session: &Session<Screencast>,
    prev_token: Option<String>,
) -> Result<SessionState> {
    let mut select_opts = SelectSourcesOptions::default()
        .set_sources(BitFlags::from_flag(SourceType::Monitor))
        .set_multiple(true)
        // `Hidden` keeps the OS cursor out of the captured frame so edge
        // detection doesn't see the cursor as an edge. The compositor
        // still renders a cursor on top of our overlay surface.
        .set_cursor_mode(CursorMode::Hidden)
        .set_persist_mode(PersistMode::ExplicitlyRevoked);
    if let Some(t) = prev_token.as_deref() {
        select_opts = select_opts.set_restore_token(t);
    }
    proxy
        .select_sources(session, select_opts)
        .await
        .map_err(|e| PlatformError::Portal {
            reason: format!("select_sources: {e}"),
        })?
        .response()
        .map_err(|e| PlatformError::Portal {
            reason: format!("select_sources response: {e}"),
        })?;

    let started = proxy
        .start(session, None, StartCastOptions::default())
        .await
        .map_err(|e| PlatformError::Portal {
            reason: format!("start: {e}"),
        })?
        .response()
        .map_err(|e| PlatformError::Portal {
            reason: format!("start response: {e}"),
        })?;

    let pipewire_fd = proxy
        .open_pipe_wire_remote(session, OpenPipeWireRemoteOptions::default())
        .await
        .map_err(|e| PlatformError::Portal {
            reason: format!("open_pipe_wire_remote: {e}"),
        })?;

    let streams: Vec<StreamInfo> = started
        .streams()
        .iter()
        .map(|s: &PortalStream| StreamInfo {
            node_id: s.pipe_wire_node_id(),
            position: s.position(),
            size: s.size(),
            stream_id: s.id().map(String::from),
        })
        .collect();

    Ok(SessionState {
        streams,
        pipewire_fd,
        restore_token: started.restore_token().map(String::from),
    })
}

fn token_path() -> Option<PathBuf> {
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(config_home.join("vernier").join("screencast.token"))
}

fn token_path_display() -> String {
    token_path()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "<no $HOME>".into())
}

fn load_token() -> Option<String> {
    let path = token_path()?;
    let s = fs::read_to_string(&path).ok()?.trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

fn save_token(token: &str) -> io::Result<()> {
    let Some(path) = token_path() else {
        return Ok(());
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fifo_drain_selects_last_item_and_counts_discarded_items() {
        assert_eq!(take_fifo_newest(Vec::<u8>::new()), None);
        assert_eq!(take_fifo_newest(vec![7]), Some((7, 0)));
        assert_eq!(take_fifo_newest(vec![1, 2, 3, 4]), Some((4, 3)));
    }

    fn stream(node_id: u32, position: Option<(i32, i32)>) -> StreamInfo {
        StreamInfo {
            node_id,
            position,
            size: None,
            stream_id: None,
        }
    }

    fn nodes(streams: Vec<&StreamInfo>) -> Vec<u32> {
        streams.iter().map(|stream| stream.node_id).collect()
    }

    const STRIP: OutputMatch = OutputMatch {
        position: (836, 1728),
        pixels: (2560, 720),
        size_is_shared: false,
    };

    #[test]
    fn streams_with_distinct_positions_are_told_apart_by_position() {
        let streams = [stream(10, Some((0, 0))), stream(11, Some((836, 1728)))];
        assert_eq!(nodes(streams_for(&streams, &STRIP)), [11]);
        // Position settles it even between outputs of the same size.
        let twin = OutputMatch {
            size_is_shared: true,
            ..STRIP
        };
        assert_eq!(nodes(streams_for(&streams, &twin)), [11]);
        // An output the share does not include has no stream.
        let absent = OutputMatch {
            position: (5000, 0),
            ..STRIP
        };
        assert!(streams_for(&streams, &absent).is_empty());
    }

    #[test]
    fn a_lone_stream_is_trusted_only_for_an_output_of_unique_size() {
        // xdg-desktop-portal-hyprland reports (0, 0) whichever output was
        // picked, so the position says nothing about which one it is.
        let streams = [stream(10, Some((0, 0)))];
        assert_eq!(nodes(streams_for(&streams, &STRIP)), [10]);
        let twin = OutputMatch {
            size_is_shared: true,
            ..STRIP
        };
        assert!(streams_for(&streams, &twin).is_empty());
    }

    #[test]
    fn positions_that_do_not_tell_streams_apart_are_ignored() {
        // Two streams claiming the same corner, or one with no position:
        // every stream stays a candidate and frame size decides.
        let same = [stream(10, Some((0, 0))), stream(11, Some((0, 0)))];
        assert_eq!(nodes(streams_for(&same, &STRIP)), [10, 11]);
        let missing = [stream(10, Some((0, 0))), stream(11, None)];
        assert_eq!(nodes(streams_for(&missing, &STRIP)), [10, 11]);
        let twin = OutputMatch {
            size_is_shared: true,
            ..STRIP
        };
        assert!(streams_for(&same, &twin).is_empty());
        assert!(streams_for(&[], &STRIP).is_empty());
    }

    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    /// An idle timeout no test run will reach.
    const NEVER_IDLE: Duration = Duration::from_secs(3600);

    #[derive(Default)]
    struct Tally {
        created: AtomicUsize,
        dropped: AtomicUsize,
    }

    struct Tracked(Arc<Tally>);

    impl Drop for Tracked {
        fn drop(&mut self) {
            self.0.dropped.fetch_add(1, SeqCst);
        }
    }

    fn tracked(tally: &Arc<Tally>) -> Result<Tracked> {
        tally.created.fetch_add(1, SeqCst);
        Ok(Tracked(tally.clone()))
    }

    fn failure() -> PlatformError {
        PlatformError::Other(anyhow::anyhow!("test failure"))
    }

    /// Drops made by the reaper land on its own thread, so poll for them.
    fn wait_for_drops(tally: &Tally, count: usize) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while tally.dropped.load(SeqCst) < count {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(5));
        }
        true
    }

    #[test]
    fn idle_resource_reuses_a_live_value() {
        let tally = Arc::new(Tally::default());
        let resource = IdleResource::new(NEVER_IDLE);
        for _ in 0..3 {
            resource
                .with(|| tracked(&tally), |_| Ok(()))
                .expect("use succeeds");
        }
        assert_eq!(tally.created.load(SeqCst), 1);
        assert_eq!(tally.dropped.load(SeqCst), 0);
    }

    #[test]
    fn idle_resource_drops_an_idle_value_and_recreates_it_on_next_use() {
        let tally = Arc::new(Tally::default());
        let resource = IdleResource::new(Duration::from_millis(20));
        resource
            .with(|| tracked(&tally), |_| Ok(()))
            .expect("first use succeeds");
        assert!(wait_for_drops(&tally, 1), "idle value was never dropped");

        resource
            .with(|| tracked(&tally), |_| Ok(()))
            .expect("second use succeeds");
        assert_eq!(tally.created.load(SeqCst), 2);
    }

    #[test]
    fn idle_resource_discards_the_value_when_its_use_fails() {
        let tally = Arc::new(Tally::default());
        let resource = IdleResource::new(NEVER_IDLE);
        let failed: Result<()> = resource.with(|| tracked(&tally), |_| Err(failure()));
        assert!(failed.is_err());
        assert_eq!(tally.dropped.load(SeqCst), 1);

        resource
            .with(|| tracked(&tally), |_| Ok(()))
            .expect("use after a failure succeeds");
        assert_eq!(tally.created.load(SeqCst), 2);
    }

    #[test]
    fn idle_resource_reports_a_failed_creation_and_retries() {
        let tally = Arc::new(Tally::default());
        let resource = IdleResource::<Tracked>::new(NEVER_IDLE);
        assert!(resource.with(|| Err(failure()), |_| Ok(())).is_err());

        resource
            .with(|| tracked(&tally), |_| Ok(()))
            .expect("use after a failed creation succeeds");
        assert_eq!(tally.created.load(SeqCst), 1);
        assert_eq!(tally.dropped.load(SeqCst), 0);
    }

    #[test]
    fn idle_resource_releases_its_value_when_dropped() {
        let tally = Arc::new(Tally::default());
        let resource = IdleResource::new(NEVER_IDLE);
        resource
            .with(|| tracked(&tally), |_| Ok(()))
            .expect("use succeeds");
        drop(resource);
        assert!(
            wait_for_drops(&tally, 1),
            "reaper kept the value alive after its owner was dropped"
        );
    }

    fn frame(marker: u8) -> CapturedFrame {
        CapturedFrame {
            width: 1,
            height: 1,
            stride: 4,
            format: VideoFormat::BGRA,
            pixels: vec![marker; 4],
        }
    }

    #[test]
    fn frame_store_waits_for_the_first_frame() {
        let store = Arc::new(FrameStore::default());
        let publisher = thread::spawn({
            let store = store.clone();
            move || {
                thread::sleep(Duration::from_millis(20));
                store.publish(7, frame(1));
            }
        });
        let first = store
            .latest(7, Duration::from_secs(5))
            .expect("frame arrives within the timeout");
        assert_eq!(first.pixels, vec![1; 4]);
        publisher.join().expect("publisher thread");
    }

    #[test]
    fn frame_store_returns_the_newest_frame_without_waiting() {
        let store = FrameStore::default();
        store.publish(7, frame(1));
        store.publish(7, frame(2));
        let newest = store.latest(7, Duration::ZERO).expect("frame is cached");
        assert_eq!(newest.pixels, vec![2; 4]);
    }

    #[test]
    fn frame_store_gives_up_when_the_stream_stays_silent() {
        let store = FrameStore::default();
        store.publish(8, frame(1));
        assert!(store.latest(7, Duration::from_millis(10)).is_none());
    }
}
