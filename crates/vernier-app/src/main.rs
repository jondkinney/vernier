use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant};
use vernier_core::{
    EdgeBias, EdgeQuad, FrameView, InteractionMode, Measurement, Px, RoundingMode, Settings,
    ShortcutSettings, SnapPoint, Tolerance, classify_aspect, detect_edges, shrink_to_content_frac,
    shrink_to_content_with_bg_frac,
};
use vernier_platform::{
    Accelerator, Color as PlatColor, CursorKind, Frame, Guide, GuideAxis, HeldRect, HotkeyId, Hud,
    HudAxis, HudContextMenu, HudContextMenuIcon, HudContextMenuItem, HudEdge, HudKind,
    HudMeasurementFormat, HudRounding, HudToast, MonitorId, MonitorInfo, NativeFrame, Platform,
    PlatformEvent, StuckMeasurement, TrayMenu,
};

mod capture_worker;
use capture_worker::CaptureWorker;

/// Pointer-driven HUD redraw ceiling. Linux forwards every pointer
/// state: the Wayland backend uses `wl_surface.frame()` as the
/// authoritative compositor backpressure and coalesces updates until
/// the compositor requests another frame. That preserves the final
/// sample of a motion burst instead of leaving the crosshair one event
/// behind. Other backends retain the conservative 60 Hz cap.
#[cfg(target_os = "linux")]
const HUD_POINTER_REDRAW_INTERVAL: Duration = Duration::ZERO;
#[cfg(not(target_os = "linux"))]
const HUD_POINTER_REDRAW_INTERVAL: Duration = Duration::from_millis(16);

/// Nudge redraws remain capped at ~60 Hz. Position updates are never
/// dropped; only their buffer commits are coalesced.
const HUD_REDRAW_INTERVAL: Duration = Duration::from_millis(16);

/// The shell companion heartbeats every five seconds. A fifteen-second
/// lease tolerates two missed beats while still restoring the generic
/// tray item promptly after a shell crash or reload.
const COMPANION_LEASE_DURATION: Duration = Duration::from_secs(15);
/// Prepared captures are one-shot and normally live only while the companion
/// popup is open. The hard limit prevents a crashed shell from pinning an
/// 85 MB 6K frame indefinitely, while still allowing the user to leave the
/// popup open long enough to read it before starting a measurement.
const PREPARED_ACTIVATION_TTL: Duration = Duration::from_secs(5 * 60);
const COMPANION_ACTIVATION_PROTOCOL: u32 = 1;

// How long the `R` refresh-capture blinks the overlay transparent
// before recapturing. On Wayland the overlay is part of the
// compositor's screencast, so it has to be off-screen long enough for
// one clean compositor frame to land — otherwise the recapture
// photographs our own frozen frame. A fixed settle is fine for a
// shutter-style action; covers commit + recomposite + screencast
// delivery with margin.
const FREEZE_RECAPTURE_SETTLE: Duration = Duration::from_millis(120);
#[derive(Parser, Debug)]
#[command(name = "vernier", version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Toggle the running vernier daemon's overlay via the IPC socket.
    /// Use this in compositor configs that bind the key directly when the
    /// `GlobalShortcuts` portal is unavailable (e.g. Hyprland: `bind = ALT
    /// SHIFT, P, exec, vernier toggle`).
    Toggle,
    /// Start the daemon if it is not already running; otherwise exit successfully.
    Start,
    /// Ensure the running vernier daemon's measurement overlay is active.
    /// Unlike `toggle`, this is idempotent and is safe for declarative shell UI.
    Activate,
    /// Ensure the running vernier daemon's measurement overlay is inactive.
    /// Persisted guides and measurements remain visible in background mode.
    Deactivate,
    /// Print a one-line JSON snapshot of the running daemon's state.
    Status,
    /// Clear all held rectangles, guides, and pinned measurements.
    /// Measurement mode stays active; an idle background overlay is hidden.
    Clear,
    /// Manage the temporary lease used by a shell-native companion.
    #[command(subcommand)]
    Companion(CompanionCmd),
    /// Tell the running vernier daemon to quit.
    Quit,
    /// Ask the running daemon to capture the primary monitor and write a PNG.
    Capture {
        /// Output PNG path.
        path: PathBuf,
    },
    /// Run the edge detector on the latest captured frame at the given pixel
    /// coordinates and print the four cardinal candidates.
    DetectEdges {
        /// X coordinate in the frame's pixel space.
        x: i32,
        /// Y coordinate in the frame's pixel space.
        y: i32,
        /// Color tolerance (sum-of-channel difference, 0..=765). Default 30.
        #[arg(long, default_value_t = 30)]
        tolerance: u32,
        /// Override the edge-localization bias for this one call:
        /// `inner` | `midpoint` | `outer`. When omitted, uses the
        /// daemon's configured bias.
        #[arg(long)]
        bias: Option<String>,
    },
    /// Open the preferences window. Reads the current settings from
    /// `~/.config/vernier/settings.toml`, lets the user edit them
    /// across the General / Screenshots / Tolerance / Appearance /
    /// Integrations / Shortcuts / About sections, and pings the
    /// running daemon to reload after each save.
    Prefs,
    /// Tell the running daemon to re-read its settings file. Sent
    /// automatically by the prefs window after each save.
    ReloadSettings,
    /// Install the desktop entry and app icons into the XDG data
    /// directory, then exit — without starting the daemon. The
    /// daemon does this on every start anyway, so this is only
    /// needed to register a freshly `cargo install`ed binary with
    /// app launchers before its first run.
    InstallDesktop,
    /// Report which external tools Vernier relies on
    /// (grim, slurp, wl-clipboard, libnotify) and whether a
    /// `GlobalShortcuts` portal backend is installed.
    Doctor,
}

#[derive(Subcommand, Debug)]
enum CompanionCmd {
    /// Attach (or heartbeat) a shell companion and make the generic tray item passive.
    Attach,
    /// Capture and pin a popup-free frame before the companion opens its UI.
    PrepareActivate,
    /// Consume a prepared frame and enter measurement mode.
    Activate {
        /// Opaque one-shot token returned by `prepare-activate`.
        token: String,
    },
    /// Release a prepared frame when its companion popup closes unused.
    CancelActivate {
        /// Opaque token returned by `prepare-activate`.
        token: String,
    },
}

/// Versioned, shell-friendly snapshot returned by `vernier status`.
///
/// Keep fields additive within a schema version: companion UIs can
/// safely ignore fields they do not understand, while a future
/// incompatible change can bump `schema_version`.
#[derive(Debug, Serialize, PartialEq, Eq)]
struct DaemonStatus {
    schema_version: u32,
    app_version: String,
    build_id: String,
    measurement_active: bool,
    interaction_mode: String,
    overlay_visible: bool,
    background_mode: bool,
    companion_attached: bool,
    companion_activation_protocol: u32,
    clear_supported: bool,
    toggle_shortcut: Option<String>,
    clear_and_exit_shortcut: Option<String>,
    held_rect_count: usize,
    guide_count: usize,
    stuck_measurement_count: usize,
}

impl DaemonStatus {
    fn snapshot(
        mode: &InteractionMode,
        held_rect_count: usize,
        guide_count: usize,
        stuck_measurement_count: usize,
        companion_attached: bool,
        shortcuts: &ShortcutSettings,
    ) -> Self {
        let measurement_active = !matches!(mode, InteractionMode::Idle);
        let has_persisted_content =
            held_rect_count > 0 || guide_count > 0 || stuck_measurement_count > 0;
        Self {
            schema_version: 1,
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            build_id: vernier_core::build_id(),
            measurement_active,
            interaction_mode: interaction_mode_name(mode).to_owned(),
            overlay_visible: measurement_active || has_persisted_content,
            background_mode: !measurement_active && has_persisted_content,
            companion_attached,
            companion_activation_protocol: COMPANION_ACTIVATION_PROTOCOL,
            clear_supported: true,
            toggle_shortcut: canonical_configured_shortcut(&shortcuts.toggle),
            clear_and_exit_shortcut: canonical_configured_shortcut(&shortcuts.clear_and_exit),
            held_rect_count,
            guide_count,
            stuck_measurement_count,
        }
    }

    fn to_json_line(&self) -> serde_json::Result<String> {
        serde_json::to_string(self).map(|json| format!("{json}\n"))
    }
}

fn interaction_mode_name(mode: &InteractionMode) -> &'static str {
    match mode {
        InteractionMode::Idle => "idle",
        InteractionMode::Hover { .. } => "hover",
        InteractionMode::Drawing { .. } => "drawing",
        InteractionMode::Held { .. } => "held",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MeasurementControl {
    Toggle,
    Activate,
    Deactivate,
}

/// Short, renewable ownership lease for a shell-native companion.
/// If its process or Quickshell disappears, the lack of heartbeats
/// automatically makes Vernier's generic tray item Active again.
#[derive(Debug, Default, PartialEq, Eq)]
struct CompanionLease {
    attached: bool,
    generation: u64,
}

impl CompanionLease {
    fn attach(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.attached = true;
        self.generation
    }

    /// Expire only the latest heartbeat; stale timer events are ignored.
    /// Returns true when the tray needs to be restored.
    fn expire(&mut self, generation: u64) -> bool {
        if self.attached && self.generation == generation {
            self.attached = false;
            true
        } else {
            false
        }
    }
}

#[derive(Debug)]
struct PreparedActivation {
    token: String,
    expires_at: Instant,
    monitor: MonitorId,
    frame: NativeFrame,
}

#[derive(Debug, Default)]
struct PreparedActivationStore {
    next_token: u64,
    pending: Option<PreparedActivation>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreparedActivationError {
    Missing,
    TokenMismatch,
    Expired,
    MonitorChanged,
}

impl std::fmt::Display for PreparedActivationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::Missing => "no prepared activation is pending",
            Self::TokenMismatch => "prepared activation token is stale or invalid",
            Self::Expired => "prepared activation token has expired",
            Self::MonitorChanged => "the prepared activation monitor has changed",
        };
        formatter.write_str(message)
    }
}

impl PreparedActivationStore {
    /// Invalidate any older preparation before a new capture starts. This is
    /// the latest-wins boundary even when the new synchronous capture fails.
    fn invalidate(&mut self) {
        self.pending = None;
    }

    fn prepare(&mut self, frame: NativeFrame, monitor: MonitorId, now: Instant) -> String {
        self.next_token = self.next_token.wrapping_add(1);
        if self.next_token == 0 {
            self.next_token = 1;
        }
        let token = format!("{:016x}", self.next_token);
        self.pending = Some(PreparedActivation {
            token: token.clone(),
            expires_at: now + PREPARED_ACTIVATION_TTL,
            monitor,
            frame,
        });
        token
    }

    fn consume(
        &mut self,
        token: &str,
        monitor: MonitorId,
        now: Instant,
    ) -> std::result::Result<NativeFrame, PreparedActivationError> {
        let Some(prepared) = self.pending.as_ref() else {
            return Err(PreparedActivationError::Missing);
        };
        if now >= prepared.expires_at {
            self.pending = None;
            return Err(PreparedActivationError::Expired);
        }
        if prepared.token != token {
            return Err(PreparedActivationError::TokenMismatch);
        }
        if prepared.monitor != monitor {
            self.pending = None;
            return Err(PreparedActivationError::MonitorChanged);
        }
        Ok(self
            .pending
            .take()
            .expect("prepared frame checked above")
            .frame)
    }

    fn cancel(&mut self, token: &str) -> bool {
        if self
            .pending
            .as_ref()
            .is_some_and(|prepared| prepared.token == token)
        {
            self.pending = None;
            true
        } else {
            false
        }
    }

    fn expire(&mut self, token: &str, now: Instant) -> bool {
        if self
            .pending
            .as_ref()
            .is_some_and(|prepared| prepared.token == token && now >= prepared.expires_at)
        {
            self.pending = None;
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Serialize)]
struct PreparedActivationReply<'a> {
    schema_version: u32,
    token: &'a str,
    expires_in_ms: u64,
}

fn prepared_activation_json(token: &str) -> serde_json::Result<String> {
    serde_json::to_string(&PreparedActivationReply {
        schema_version: COMPANION_ACTIVATION_PROTOCOL,
        token,
        expires_in_ms: PREPARED_ACTIVATION_TTL.as_millis() as u64,
    })
    .map(|json| format!("{json}\n"))
}

/// Decide whether a shell control request should cross the active/idle
/// boundary. `activate` and `deactivate` intentionally become no-ops
/// when the daemon is already in the requested state.
fn should_transition_measurement(mode: &InteractionMode, control: MeasurementControl) -> bool {
    match control {
        MeasurementControl::Toggle => true,
        MeasurementControl::Activate => matches!(mode, InteractionMode::Idle),
        MeasurementControl::Deactivate => !matches!(mode, InteractionMode::Idle),
    }
}

/// A prepared frame is valid only for the exact primary-output snapshot that
/// produced it. Names matter because grim selects by name; geometry and scale
/// determine the frame-to-overlay coordinate mapping; primary status controls
/// which output the daemon targets.
fn primary_monitor_changed(current: &MonitorInfo, candidate: Option<&MonitorInfo>) -> bool {
    candidate.is_none_or(|candidate| {
        candidate.id != current.id
            || candidate.name != current.name
            || candidate.bounds != current.bounds
            || candidate.scale_factor.to_bits() != current.scale_factor.to_bits()
            || candidate.is_primary != current.is_primary
    })
}

/// The monitor to keep working on after the display list changed: the one in
/// use while it is still connected, otherwise the primary, otherwise any.
fn tracked_monitor(fresh: &[MonitorInfo], in_use: MonitorId) -> Option<MonitorInfo> {
    fresh
        .iter()
        .find(|monitor| monitor.id == in_use)
        .or_else(|| fresh.iter().find(|monitor| monitor.is_primary))
        .or_else(|| fresh.first())
        .cloned()
}

/// Held measurements and guides left on a screen Vernier has since moved
/// away from.
#[derive(Default)]
struct ParkedContent {
    held_rects: Vec<HeldRect>,
    guides: Vec<Guide>,
    stuck_measurements: Vec<StuckMeasurement>,
}

impl ParkedContent {
    fn is_empty(&self) -> bool {
        self.held_rects.is_empty() && self.guides.is_empty() && self.stuck_measurements.is_empty()
    }
}

/// Content is positioned in its own screen's coordinates, so it cannot be
/// carried to another screen. Leaving `from` parks what is on it under that
/// screen's name; arriving at `to` brings back what was parked there.
fn swap_parked_content(
    parked: &mut std::collections::HashMap<String, ParkedContent>,
    from: &str,
    to: &str,
    held_rects: &mut Vec<HeldRect>,
    guides: &mut Vec<Guide>,
    stuck_measurements: &mut Vec<StuckMeasurement>,
) {
    let arriving = parked.remove(to).unwrap_or_default();
    let leaving = ParkedContent {
        held_rects: std::mem::replace(held_rects, arriving.held_rects),
        guides: std::mem::replace(guides, arriving.guides),
        stuck_measurements: std::mem::replace(stuck_measurements, arriving.stuck_measurements),
    };
    if !leaving.is_empty() {
        parked.insert(from.to_owned(), leaving);
    }
}

/// The screen Vernier is working on, with what belongs to it.
struct ActiveScreen<'a> {
    monitor: &'a mut MonitorInfo,
    overlay: &'a mut vernier_platform::OverlayHandle,
    held_rects: &'a mut Vec<HeldRect>,
    guides: &'a mut Vec<Guide>,
    stuck_measurements: &'a mut Vec<StuckMeasurement>,
    parked: &'a mut std::collections::HashMap<String, ParkedContent>,
    pointer: OverlayPointerMemory<'a>,
}

/// What the app last asked of the overlay about the system pointer: whether
/// to show it, and whether as a pointing hand. Kept so the overlay is only
/// asked when the answer changes.
struct OverlayPointerMemory<'a> {
    system_pointer_visible: &'a mut bool,
    pointing_hand_cursor: &'a mut bool,
}

/// Put a newly made overlay in place of the one in use.
///
/// The pointer memory is about one surface. A new surface has been asked
/// nothing, and hides the system pointer once it takes input, so the memory
/// starts over with it. Carried across, a pointer left showing (measurement
/// ended with it inside a held rectangle) still reads as showing: nothing asks
/// for it again, and it stays hidden inside every rectangle on the new
/// overlay, where Vernier draws no pointer of its own.
fn replace_overlay(
    current: &mut vernier_platform::OverlayHandle,
    fresh: vernier_platform::OverlayHandle,
    pointer: OverlayPointerMemory<'_>,
) {
    *current = fresh;
    *pointer.system_pointer_visible = false;
    *pointer.pointing_hand_cursor = false;
}

/// Move to the screen the pointer is on, before a measurement starts there.
/// Returns whether the screen changed.
///
/// Vernier has one overlay, on one screen at a time. Without this it stayed
/// on the screen it started on, so a measurement begun on any other screen
/// opened on the wrong one.
fn follow_pointer_monitor(platform: &Arc<dyn Platform>, screen: ActiveScreen<'_>) -> bool {
    let target = match platform.pointer_monitor() {
        Ok(Some(id)) if id != screen.monitor.id => id,
        Ok(_) => return false,
        Err(error) => {
            log::debug!("pointer monitor lookup failed: {error:#}");
            return false;
        }
    };
    let next = platform
        .monitors()
        .ok()
        .and_then(|all| all.into_iter().find(|monitor| monitor.id == target));
    let Some(next) = next else {
        return false;
    };
    // Build the new overlay before giving up the old one, so a failure
    // leaves Vernier working on the screen it was on.
    let overlay = match platform.create_overlay(next.id) {
        Ok(overlay) => overlay,
        Err(error) => {
            log::warn!("could not move the overlay to {}: {error:#}", next.name);
            return false;
        }
    };
    log::info!(
        "following the pointer: {} -> {} ({}x{} scale={})",
        screen.monitor.name,
        next.name,
        next.bounds.w,
        next.bounds.h,
        next.scale_factor
    );
    replace_overlay(screen.overlay, overlay, screen.pointer);
    swap_parked_content(
        screen.parked,
        &screen.monitor.name,
        &next.name,
        screen.held_rects,
        screen.guides,
        screen.stuck_measurements,
    );
    *screen.monitor = next;
    set_primary_scale_factor(screen.monitor.scale_factor);
    true
}

fn prepared_capture_needs_overlay_hide(
    mode: &InteractionMode,
    has_persisted_content: bool,
    overlay_visible: bool,
) -> bool {
    matches!(mode, InteractionMode::Idle) && has_persisted_content && overlay_visible
}

fn daemon_start_needed(responsive: bool) -> bool {
    !responsive
}

fn launch_daemon() -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        vernier_platform::bootstrap_main(|| {
            if let Err(e) = run_daemon() {
                log::error!("daemon exited with error: {e:#}");
            }
        });
    }
    #[cfg(not(target_os = "macos"))]
    {
        run_daemon()
    }
}

#[cfg(test)]
mod shell_api_tests {
    use super::*;

    #[test]
    fn shell_commands_parse_without_ambiguous_arguments() {
        assert!(matches!(
            Cli::try_parse_from(["vernier", "status"])
                .expect("status parses")
                .command,
            Some(Cmd::Status)
        ));
        assert!(matches!(
            Cli::try_parse_from(["vernier", "clear"])
                .expect("clear parses")
                .command,
            Some(Cmd::Clear)
        ));
        assert!(matches!(
            Cli::try_parse_from(["vernier", "start"])
                .expect("start parses")
                .command,
            Some(Cmd::Start)
        ));
        assert!(matches!(
            Cli::try_parse_from(["vernier", "activate"])
                .expect("activate parses")
                .command,
            Some(Cmd::Activate)
        ));
        assert!(matches!(
            Cli::try_parse_from(["vernier", "deactivate"])
                .expect("deactivate parses")
                .command,
            Some(Cmd::Deactivate)
        ));
        assert!(matches!(
            Cli::try_parse_from(["vernier", "companion", "attach"])
                .expect("companion attach parses")
                .command,
            Some(Cmd::Companion(CompanionCmd::Attach))
        ));
        assert!(matches!(
            Cli::try_parse_from(["vernier", "companion", "prepare-activate"])
                .expect("companion prepare parses")
                .command,
            Some(Cmd::Companion(CompanionCmd::PrepareActivate))
        ));
        assert!(matches!(
            Cli::try_parse_from(["vernier", "companion", "activate", "opaque"])
                .expect("companion activation parses")
                .command,
            Some(Cmd::Companion(CompanionCmd::Activate { token })) if token == "opaque"
        ));
        assert!(matches!(
            Cli::try_parse_from(["vernier", "companion", "cancel-activate", "opaque"])
                .expect("companion cancellation parses")
                .command,
            Some(Cmd::Companion(CompanionCmd::CancelActivate { token })) if token == "opaque"
        ));
    }

    #[test]
    fn status_is_a_single_versioned_json_line() {
        let shortcuts = ShortcutSettings::default();
        let status = DaemonStatus::snapshot(&InteractionMode::Idle, 2, 1, 3, true, &shortcuts);
        let line = status.to_json_line().expect("status serializes");
        let value: serde_json::Value =
            serde_json::from_str(line.trim_end()).expect("valid status json");

        assert_eq!(line.matches('\n').count(), 1);
        assert!(line.ends_with('\n'));
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["app_version"], env!("CARGO_PKG_VERSION"));
        assert!(value["build_id"].is_string());
        assert_eq!(value["measurement_active"], false);
        assert_eq!(value["interaction_mode"], "idle");
        assert_eq!(value["overlay_visible"], true);
        assert_eq!(value["background_mode"], true);
        assert_eq!(value["companion_attached"], true);
        assert_eq!(
            value["companion_activation_protocol"],
            COMPANION_ACTIVATION_PROTOCOL
        );
        assert_eq!(value["clear_supported"], true);
        assert_eq!(value["toggle_shortcut"], shortcuts.toggle);
        assert_eq!(value["clear_and_exit_shortcut"], shortcuts.clear_and_exit);
        assert_eq!(value["held_rect_count"], 2);
        assert_eq!(value["guide_count"], 1);
        assert_eq!(value["stuck_measurement_count"], 3);
    }

    #[test]
    fn active_status_is_visible_without_persisted_content() {
        let mode = InteractionMode::Hover {
            cursor: Px::new(10, 20),
        };
        let status = DaemonStatus::snapshot(&mode, 0, 0, 0, false, &ShortcutSettings::default());

        assert!(status.measurement_active);
        assert_eq!(status.interaction_mode, "hover");
        assert!(status.overlay_visible);
        assert!(!status.background_mode);
        assert!(!status.companion_attached);
    }

    #[test]
    fn status_shortcuts_are_live_canonical_bindings_and_hide_invalid_values() {
        let mut shortcuts = ShortcutSettings {
            toggle: "shift+control+f".to_owned(),
            clear_and_exit: "option+delete".to_owned(),
            ..ShortcutSettings::default()
        };
        let status = DaemonStatus::snapshot(&InteractionMode::Idle, 0, 0, 0, true, &shortcuts);

        assert_eq!(status.toggle_shortcut.as_deref(), Some("CTRL+SHIFT+F"));
        assert_eq!(
            status.clear_and_exit_shortcut.as_deref(),
            Some("ALT+DELETE")
        );

        shortcuts.toggle.clear();
        shortcuts.clear_and_exit = "not-a-key".to_owned();
        let status = DaemonStatus::snapshot(&InteractionMode::Idle, 0, 0, 0, true, &shortcuts);
        assert_eq!(status.toggle_shortcut, None);
        assert_eq!(status.clear_and_exit_shortcut, None);
    }

    #[test]
    fn activate_and_deactivate_are_idempotent() {
        let idle = InteractionMode::Idle;
        let active = InteractionMode::Hover {
            cursor: Px::default(),
        };

        assert!(should_transition_measurement(
            &idle,
            MeasurementControl::Activate
        ));
        assert!(!should_transition_measurement(
            &active,
            MeasurementControl::Activate
        ));
        assert!(!should_transition_measurement(
            &idle,
            MeasurementControl::Deactivate
        ));
        assert!(should_transition_measurement(
            &active,
            MeasurementControl::Deactivate
        ));
        assert!(should_transition_measurement(
            &idle,
            MeasurementControl::Toggle
        ));
        assert!(should_transition_measurement(
            &active,
            MeasurementControl::Toggle
        ));
    }

    #[test]
    fn companion_lease_ignores_stale_expiry_and_restores_once() {
        let mut lease = CompanionLease::default();
        let first = lease.attach();
        let latest = lease.attach();

        assert!(lease.attached);
        assert!(!lease.expire(first));
        assert!(lease.attached);
        assert!(lease.expire(latest));
        assert!(!lease.attached);
        assert!(!lease.expire(latest));

        let renewed = lease.attach();
        assert!(lease.attached);
        assert!(lease.expire(renewed));
    }

    #[test]
    fn start_is_only_needed_without_a_responsive_daemon() {
        assert!(daemon_start_needed(false));
        assert!(!daemon_start_needed(true));
    }

    #[test]
    fn prepared_commands_outlive_the_daemons_reply_deadline() {
        assert_eq!(
            client_command_timeout("companion prepare-activate"),
            Duration::from_secs(6)
        );
        assert_eq!(
            client_command_timeout("companion activate token"),
            Duration::from_secs(6)
        );
        assert_eq!(
            client_command_timeout("companion cancel-activate token"),
            Duration::from_secs(6)
        );
        assert_eq!(
            client_command_timeout("companion attach"),
            Duration::from_secs(3)
        );
        assert_eq!(client_command_timeout("status"), Duration::from_secs(3));
    }

    fn primary_monitor() -> MonitorInfo {
        MonitorInfo {
            id: MonitorId(7),
            name: "DP-2".to_owned(),
            bounds: vernier_platform::Rect::new(10, 20, 1920, 1080),
            scale_factor: 1.5,
            is_primary: true,
        }
    }

    fn strip_monitor() -> MonitorInfo {
        MonitorInfo {
            id: MonitorId(8),
            name: "DP-6".to_owned(),
            bounds: vernier_platform::Rect::new(836, 1728, 1280, 360),
            scale_factor: 2.0,
            is_primary: false,
        }
    }

    #[test]
    fn display_changes_track_the_monitor_in_use_not_the_primary() {
        let primary = primary_monitor();
        let strip = strip_monitor();
        let both = [primary.clone(), strip.clone()];
        // Working on the second screen: a display poll must not pull the
        // overlay back to the primary.
        assert_eq!(tracked_monitor(&both, strip.id).unwrap().name, "DP-6");
        assert!(!primary_monitor_changed(
            &strip,
            tracked_monitor(&both, strip.id).as_ref()
        ));
        // Its geometry changing is still noticed.
        let mut resized = strip.clone();
        resized.bounds.h = 720;
        assert!(primary_monitor_changed(
            &strip,
            tracked_monitor(&[primary.clone(), resized], strip.id).as_ref()
        ));
        // Unplugged: fall back to the primary, then to whatever is left.
        assert_eq!(
            tracked_monitor(std::slice::from_ref(&primary), strip.id)
                .unwrap()
                .name,
            "DP-2"
        );
        let mut other = strip_monitor();
        other.id = MonitorId(9);
        assert_eq!(
            tracked_monitor(std::slice::from_ref(&other), strip.id)
                .unwrap()
                .id,
            MonitorId(9)
        );
        assert!(tracked_monitor(&[], strip.id).is_none());
    }

    #[test]
    fn held_content_stays_with_the_screen_it_was_made_on() {
        let guide = |position| Guide {
            axis: GuideAxis::Horizontal,
            position,
            color_alternate: false,
            hovered: false,
        };
        let mut parked = std::collections::HashMap::new();
        let mut held_rects: Vec<HeldRect> = Vec::new();
        let mut guides = vec![guide(100), guide(200)];
        let mut stuck: Vec<StuckMeasurement> = Vec::new();

        // Leaving DP-2 for DP-6: its guides are parked, DP-6 starts clean.
        swap_parked_content(
            &mut parked,
            "DP-2",
            "DP-6",
            &mut held_rects,
            &mut guides,
            &mut stuck,
        );
        assert!(guides.is_empty());
        assert_eq!(parked["DP-2"].guides.len(), 2);

        // A guide placed on DP-6, then back to DP-2: each screen has its own.
        guides.push(guide(50));
        swap_parked_content(
            &mut parked,
            "DP-6",
            "DP-2",
            &mut held_rects,
            &mut guides,
            &mut stuck,
        );
        assert_eq!(
            guides.iter().map(|g| g.position).collect::<Vec<_>>(),
            [100, 200]
        );
        assert_eq!(parked["DP-6"].guides[0].position, 50);
        assert!(!parked.contains_key("DP-2"));

        // Leaving a screen with nothing on it parks nothing.
        guides.clear();
        swap_parked_content(
            &mut parked,
            "DP-2",
            "DP-6",
            &mut held_rects,
            &mut guides,
            &mut stuck,
        );
        assert!(!parked.contains_key("DP-2"));
        assert_eq!(guides[0].position, 50);
    }

    /// An overlay that records what it is asked about the system pointer.
    struct RecordingOverlay {
        asked_to_show_pointer: Arc<std::sync::Mutex<Vec<bool>>>,
    }

    impl vernier_platform::OverlayOps for RecordingOverlay {
        fn show(&mut self) {}
        fn hide(&mut self) {}
        fn toggle(&mut self) {}
        fn is_visible(&self) -> bool {
            false
        }
        fn monitor(&self) -> MonitorId {
            MonitorId(7)
        }
        fn set_tint(&mut self, _: PlatColor) {}
        fn set_input_capturing(&mut self, _: bool) {}
        fn set_hud(&mut self, _: Option<Hud>) {}
        fn set_system_pointer_visible(&mut self, visible: bool) {
            self.asked_to_show_pointer.lock().unwrap().push(visible);
        }
        fn confine_pointer(&mut self, _: i32, _: i32, _: i32, _: i32) {}
        fn release_pointer_confine(&mut self) {}
    }

    fn recording_overlay() -> (
        vernier_platform::OverlayHandle,
        Arc<std::sync::Mutex<Vec<bool>>>,
    ) {
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let overlay = vernier_platform::OverlayHandle::from_backend(RecordingOverlay {
            asked_to_show_pointer: asked.clone(),
        });
        (overlay, asked)
    }

    #[test]
    fn a_new_overlay_is_asked_again_to_show_the_pointer() {
        let (mut overlay, asked_of_old) = recording_overlay();
        // Measurement ended with the pointer inside a held rectangle, so the
        // old overlay was last asked to show it, as a pointing hand.
        overlay.set_system_pointer_visible(true);
        let mut system_pointer_visible = true;
        let mut pointing_hand_cursor = true;

        let (fresh, asked_of_new) = recording_overlay();
        replace_overlay(
            &mut overlay,
            fresh,
            OverlayPointerMemory {
                system_pointer_visible: &mut system_pointer_visible,
                pointing_hand_cursor: &mut pointing_hand_cursor,
            },
        );
        assert!(!system_pointer_visible);
        assert!(!pointing_hand_cursor);

        // The pointer is inside a rectangle on the new overlay. The main loop
        // asks only when the answer changes, and now it does.
        let want = true;
        if want != system_pointer_visible {
            overlay.set_system_pointer_visible(want);
        }
        assert_eq!(*asked_of_new.lock().unwrap(), [true]);
        assert_eq!(*asked_of_old.lock().unwrap(), [true]);
    }

    #[test]
    fn prepared_monitor_snapshot_detects_every_capture_relevant_change() {
        let current = primary_monitor();
        assert!(!primary_monitor_changed(&current, Some(&current)));
        assert!(primary_monitor_changed(&current, None));

        let mut changed = current.clone();
        changed.id = MonitorId(8);
        assert!(primary_monitor_changed(&current, Some(&changed)));

        let mut changed = current.clone();
        changed.name = "HDMI-A-1".to_owned();
        assert!(primary_monitor_changed(&current, Some(&changed)));

        let mut changed = current.clone();
        changed.bounds = vernier_platform::Rect::new(10, 20, 1080, 1920);
        assert!(primary_monitor_changed(&current, Some(&changed)));

        let mut changed = current.clone();
        changed.scale_factor = 2.0;
        assert!(primary_monitor_changed(&current, Some(&changed)));

        let mut changed = current.clone();
        changed.is_primary = false;
        assert!(primary_monitor_changed(&current, Some(&changed)));
    }

    #[test]
    fn prepared_capture_hides_only_a_visible_idle_persisted_overlay() {
        let idle = InteractionMode::Idle;
        let active = InteractionMode::Hover {
            cursor: Px::default(),
        };

        assert!(prepared_capture_needs_overlay_hide(&idle, true, true));
        assert!(!prepared_capture_needs_overlay_hide(&idle, false, true));
        assert!(!prepared_capture_needs_overlay_hide(&idle, true, false));
        assert!(!prepared_capture_needs_overlay_hide(&active, true, true));
    }

    fn prepared_frame(marker: u8) -> NativeFrame {
        NativeFrame {
            width: 1,
            height: 1,
            stride: 4,
            format: vernier_platform::PixelFormat::Rgba8,
            bounds: vernier_platform::Rect::new(0, 0, 1, 1),
            scale_factor: 1.0,
            pixels: vec![marker, marker, marker, 255],
        }
    }

    #[test]
    fn prepared_activation_is_latest_wins_and_one_shot() {
        let now = Instant::now();
        let monitor = MonitorId(1);
        let mut store = PreparedActivationStore::default();
        let stale = store.prepare(prepared_frame(1), monitor, now);
        let latest = store.prepare(prepared_frame(2), monitor, now);

        assert_eq!(
            store
                .consume(&stale, monitor, now)
                .expect_err("stale token must fail"),
            PreparedActivationError::TokenMismatch
        );
        let frame = store
            .consume(&latest, monitor, now)
            .expect("latest token consumes");
        assert_eq!(frame.pixels[0], 2);
        assert_eq!(
            store
                .consume(&latest, monitor, now)
                .expect_err("one-shot token must be consumed"),
            PreparedActivationError::Missing
        );
    }

    #[test]
    fn invalid_token_does_not_destroy_current_preparation() {
        let now = Instant::now();
        let monitor = MonitorId(1);
        let mut store = PreparedActivationStore::default();
        let token = store.prepare(prepared_frame(3), monitor, now);

        assert_eq!(
            store
                .consume("wrong", monitor, now)
                .expect_err("wrong token must fail"),
            PreparedActivationError::TokenMismatch
        );
        assert_eq!(
            store
                .consume(&token, monitor, now)
                .expect("valid token remains")
                .pixels[0],
            3
        );
    }

    #[test]
    fn prepared_activation_expiry_and_monitor_change_are_strict() {
        let now = Instant::now();
        let mut store = PreparedActivationStore::default();
        let expired = store.prepare(prepared_frame(4), MonitorId(1), now);
        assert_eq!(
            store
                .consume(&expired, MonitorId(1), now + PREPARED_ACTIVATION_TTL)
                .expect_err("expired token must fail"),
            PreparedActivationError::Expired
        );

        let changed = store.prepare(prepared_frame(5), MonitorId(1), now);
        assert_eq!(
            store
                .consume(&changed, MonitorId(2), now)
                .expect_err("monitor change must fail"),
            PreparedActivationError::MonitorChanged
        );
        assert_eq!(
            store
                .consume(&changed, MonitorId(1), now)
                .expect_err("monitor mismatch consumes preparation"),
            PreparedActivationError::Missing
        );
    }

    #[test]
    fn cancellation_and_expiry_only_clear_the_matching_token() {
        let now = Instant::now();
        let monitor = MonitorId(1);
        let mut store = PreparedActivationStore::default();
        let token = store.prepare(prepared_frame(6), monitor, now);

        assert!(!store.cancel("wrong"));
        assert!(!store.expire("wrong", now + PREPARED_ACTIVATION_TTL));
        assert!(store.cancel(&token));
        assert!(!store.cancel(&token));

        let token = store.prepare(prepared_frame(7), monitor, now);
        assert!(!store.expire(&token, now));
        assert!(store.expire(&token, now + PREPARED_ACTIVATION_TTL));
    }

    #[test]
    fn prepared_activation_reply_uses_string_token_and_ttl() {
        let value: serde_json::Value = serde_json::from_str(
            prepared_activation_json("0000000000000001")
                .expect("serialize reply")
                .trim(),
        )
        .expect("valid reply JSON");

        assert_eq!(value["schema_version"], COMPANION_ACTIVATION_PROTOCOL);
        assert_eq!(value["token"], "0000000000000001");
        assert_eq!(
            value["expires_in_ms"],
            PREPARED_ACTIVATION_TTL.as_millis() as u64
        );
    }

    struct CountingCapturePlatform {
        capture_calls: std::sync::atomic::AtomicUsize,
        fresh_capture: bool,
    }

    impl Platform for CountingCapturePlatform {
        fn monitors(
            &self,
        ) -> std::result::Result<Vec<vernier_platform::MonitorInfo>, vernier_platform::PlatformError>
        {
            unreachable!("not used by capture resolver test")
        }

        fn focused_app(
            &self,
        ) -> std::result::Result<
            Option<vernier_platform::AppIdentity>,
            vernier_platform::PlatformError,
        > {
            unreachable!("not used by capture resolver test")
        }

        fn capture_screen(
            &self,
            _monitor: MonitorId,
        ) -> std::result::Result<Frame, vernier_platform::PlatformError> {
            self.capture_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Err(vernier_platform::PlatformError::Unsupported {
                what: "test capture",
            })
        }

        fn capture_screen_native(
            &self,
            _monitor: MonitorId,
        ) -> std::result::Result<NativeFrame, vernier_platform::PlatformError> {
            self.capture_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Err(vernier_platform::PlatformError::Unsupported {
                what: "test capture",
            })
        }

        fn capture_screen_native_synchronous(
            &self,
            monitor: MonitorId,
        ) -> std::result::Result<NativeFrame, vernier_platform::PlatformError> {
            if self.fresh_capture {
                self.capture_calls
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(prepared_frame(91))
            } else {
                self.capture_screen_native(monitor)
            }
        }

        fn register_hotkey(
            &self,
            _accelerator: Accelerator,
            _label: &str,
        ) -> std::result::Result<HotkeyId, vernier_platform::PlatformError> {
            unreachable!("not used by capture resolver test")
        }

        fn unregister_hotkey(
            &self,
            _id: HotkeyId,
        ) -> std::result::Result<(), vernier_platform::PlatformError> {
            unreachable!("not used by capture resolver test")
        }

        fn create_overlay(
            &self,
            _monitor: MonitorId,
        ) -> std::result::Result<vernier_platform::OverlayHandle, vernier_platform::PlatformError>
        {
            unreachable!("not used by capture resolver test")
        }

        fn create_tray(
            &self,
            _menu: TrayMenu,
        ) -> std::result::Result<vernier_platform::TrayHandle, vernier_platform::PlatformError>
        {
            unreachable!("not used by capture resolver test")
        }
    }

    #[test]
    fn prepared_capture_uses_exact_frame_without_touching_platform() {
        let platform = CountingCapturePlatform {
            capture_calls: std::sync::atomic::AtomicUsize::new(0),
            fresh_capture: false,
        };
        let source = prepared_frame(37);

        let (native, background) =
            resolve_measurement_capture(&platform, MonitorId(1), Some(source), true)
                .expect("prepared capture resolves");

        assert_eq!(
            platform
                .capture_calls
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
        assert_eq!(
            native.expect("prepared native frame").pixels,
            vec![37, 37, 37, 255]
        );
        assert_eq!(
            background.expect("freeze background").pixels,
            vec![37, 37, 37, 255]
        );
    }

    #[test]
    fn ordinary_activation_uses_one_fresh_frame_for_pixels_and_background() {
        let platform = CountingCapturePlatform {
            capture_calls: std::sync::atomic::AtomicUsize::new(0),
            fresh_capture: true,
        };
        let (native, background) = resolve_measurement_capture(&platform, MonitorId(1), None, true)
            .expect("fresh capture resolves");
        assert_eq!(native.expect("native frame").pixels, vec![91, 91, 91, 255]);
        assert_eq!(
            background.expect("background").pixels,
            vec![91, 91, 91, 255]
        );
        assert_eq!(
            platform
                .capture_calls
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
    }

    #[test]
    fn ordinary_capture_failure_keeps_legacy_no_frame_activation_path() {
        let platform = CountingCapturePlatform {
            capture_calls: std::sync::atomic::AtomicUsize::new(0),
            fresh_capture: false,
        };

        let (native, background) = resolve_measurement_capture(&platform, MonitorId(1), None, true)
            .expect("ordinary capture failure is non-fatal");

        assert!(native.is_none());
        assert!(background.is_none());
        assert_eq!(
            platform
                .capture_calls
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(
        "info,zbus=warn,zbus_router=warn,tracing=warn,async_io=warn,polling=warn",
    ))
    .init();
    match cli.command {
        Some(Cmd::Toggle) => run_client_command("toggle"),
        Some(Cmd::Start) => {
            if daemon_start_needed(existing_daemon_responsive()) {
                launch_daemon()
            } else {
                Ok(())
            }
        }
        Some(Cmd::Activate) => run_client_command("activate"),
        Some(Cmd::Deactivate) => run_client_command("deactivate"),
        Some(Cmd::Status) => run_client_command("status"),
        Some(Cmd::Clear) => run_client_command("clear"),
        Some(Cmd::Companion(CompanionCmd::Attach)) => run_client_command("companion attach"),
        Some(Cmd::Companion(CompanionCmd::PrepareActivate)) => {
            run_client_command("companion prepare-activate")
        }
        Some(Cmd::Companion(CompanionCmd::Activate { token })) => {
            run_client_command(&format!("companion activate {token}"))
        }
        Some(Cmd::Companion(CompanionCmd::CancelActivate { token })) => {
            run_client_command(&format!("companion cancel-activate {token}"))
        }
        Some(Cmd::Quit) => run_client_command("quit"),
        Some(Cmd::Capture { path }) => run_client_command(&format!(
            "capture {}",
            path.canonicalize().unwrap_or(path).display()
        )),
        Some(Cmd::DetectEdges {
            x,
            y,
            tolerance,
            bias,
        }) => {
            let bias_tok = bias.map(|b| format!(" {b}")).unwrap_or_default();
            run_client_command(&format!("detect-edges {x} {y} {tolerance}{bias_tok}"))
        }
        Some(Cmd::Prefs) => run_prefs_window(),
        Some(Cmd::ReloadSettings) => run_client_command("reload-settings"),
        Some(Cmd::InstallDesktop) => run_install_desktop(),
        Some(Cmd::Doctor) => run_doctor(),
        None => {
            // If a daemon is already running, treat the bare invocation
            // as "open prefs" — matches the launcher / desktop-entry
            // expectation that double-launching surfaces the
            // preferences window rather than failing on a busy IPC
            // socket. If no daemon is up, fall through to start one.
            if existing_daemon_responsive() {
                log::info!("daemon already running; opening prefs window");
                let _ = run_client_command("open-prefs");
                Ok(())
            } else {
                launch_daemon()
            }
        }
    }
}

/// Probe the IPC socket with a bounded version round-trip. A stale socket file
/// from a crashed daemon refuses connections, while a listener that cannot
/// answer promptly is not healthy enough for `start` to treat as responsive.
fn existing_daemon_responsive() -> bool {
    use std::io::{Read, Write};

    let path = match ipc_socket_path() {
        Ok(p) => p,
        Err(_) => return false,
    };
    if !path.exists() {
        return false;
    }
    let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&path) else {
        return false;
    };
    let timeout = Some(Duration::from_millis(750));
    if stream.set_write_timeout(timeout).is_err()
        || stream.set_read_timeout(timeout).is_err()
        || stream.write_all(b"version\n").is_err()
        || stream.shutdown(std::net::Shutdown::Write).is_err()
    {
        return false;
    }
    let mut response = String::new();
    stream.read_to_string(&mut response).is_ok()
        && !response.trim().is_empty()
        && !response.trim_start().starts_with("error:")
}

/// Open the egui prefs window. After each successful save the
/// in-process callback pings the running daemon over IPC so it
/// reloads `settings.toml` without restart. The Quit button in
/// the prefs window dispatches the same `vernier quit` IPC the
/// CLI uses.
///
/// Singleton: a Unix-socket lockfile in `$XDG_RUNTIME_DIR` ensures
/// only one prefs window can be open at a time. When a second
/// `vernier prefs` is invoked, we ask Hyprland (best-effort) to
/// focus the existing window and exit immediately.
///
/// If no daemon is responsive when the launcher invokes `vernier
/// prefs` (the desktop entry's Exec line), we spawn one as a
/// detached child so the user gets the tray icon + global toggle
/// hotkey alongside the prefs window. Without this, clicking the
/// launcher after a previous Quit only opens prefs and leaves the
/// hotkey dead.
fn run_prefs_window() -> Result<()> {
    // Sequoia gotcha: a subprocess spawned by an `.accessory` daemon
    // can't self-activate via AppKit APIs (every
    // `setActivationPolicy(.Regular)` / `activate()` call silently
    // no-ops). The kernel-level `TransformProcessType` does work —
    // call it BEFORE eframe initializes AppKit so the window appears
    // in the Dock and the activate-from-daemon path actually surfaces
    // the window. No-op on non-macOS.
    #[cfg(target_os = "macos")]
    vernier_platform::promote_to_foreground_application();
    let lock_path = prefs_lock_path()?;
    let _prefs_lock = match acquire_prefs_singleton_lock(&lock_path) {
        Some(l) => l,
        None => {
            log::info!(
                "prefs window already open (lock at {}); focusing existing one",
                lock_path.display()
            );
            // Best-effort raise: only meaningful on Hyprland, but
            // safe to ignore failures elsewhere — the existing
            // window is already on screen.
            let _ = std::process::Command::new("hyprctl")
                .args(["dispatch", "focuswindow", "class:vernier-prefs"])
                .output();
            return Ok(());
        }
    };
    let static_bind = static_vernier_bind_in_hypr_config();
    if !existing_daemon_responsive() {
        if let Ok(exe) = std::env::current_exe() {
            match std::process::Command::new(&exe).spawn() {
                Ok(c) => log::info!("daemon auto-spawned by prefs launcher (pid {})", c.id()),
                Err(e) => log::warn!("could not spawn daemon: {e:#}"),
            }
            // Brief pause so the daemon binds the IPC socket before
            // the prefs window starts pinging it on Save.
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
    let on_saved: Box<dyn FnMut() + Send> = Box::new(|| {
        // Best-effort: if no daemon is running, the prefs window
        // still works — settings just take effect on next launch.
        if let Err(e) = run_client_command("reload-settings") {
            log::debug!("daemon reload ping failed (ok if not running): {e:#}");
        }
    });
    let on_quit: Box<dyn FnMut() + Send> = Box::new(|| {
        if let Err(e) = run_client_command("quit") {
            log::warn!("daemon quit IPC failed: {e:#}");
        }
    });
    vernier_ui::run_prefs(on_saved, on_quit, static_bind)
}

fn client_command_timeout(cmd: &str) -> Duration {
    if cmd == "companion prepare-activate"
        || cmd.starts_with("companion activate ")
        || cmd.starts_with("companion cancel-activate ")
    {
        // These requests use the daemon's five-second prepared-activation
        // reply budget. Keep the outer socket deadline strictly larger so a
        // bounded server error reaches the caller instead of looking like an
        // unrelated client-side timeout.
        Duration::from_secs(6)
    } else {
        Duration::from_secs(3)
    }
}

fn run_client_command(cmd: &str) -> Result<()> {
    let path = ipc_socket_path()?;
    let mut stream = std::os::unix::net::UnixStream::connect(&path)
        .with_context(|| format!("connect to {} (is the daemon running?)", path.display()))?;
    use std::io::{Read, Write};
    let timeout = client_command_timeout(cmd);
    stream.set_write_timeout(Some(timeout))?;
    stream.set_read_timeout(Some(timeout))?;
    stream.write_all(cmd.as_bytes())?;
    stream.write_all(b"\n")?;
    stream
        .shutdown(std::net::Shutdown::Write)
        .with_context(|| "shutdown write half of ipc socket")?;
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .with_context(|| format!("read daemon reply for {cmd:?}"))?;
    let response = String::from_utf8_lossy(&response);
    if response.trim_start().starts_with("error:") {
        bail!("{}", response.trim());
    }
    let reply_required = cmd == "status"
        || cmd == "clear"
        || cmd.starts_with("companion ")
        || cmd.starts_with("detect-edges ");
    if reply_required && response.trim().is_empty() {
        bail!("daemon returned no reply for {cmd:?}");
    }
    let is_silent_ack =
        (cmd == "clear" || cmd.starts_with("companion ")) && response.trim() == "ok";
    if !response.is_empty() && !is_silent_ack {
        print!("{response}");
    }
    Ok(())
}

fn run_daemon() -> Result<()> {
    // Capture build_id NOW, before anything else might rebuild the
    // on-disk binary. Stored inside vernier_core via OnceLock; the
    // `version` IPC handler reads the cached value rather than
    // re-stat'ing the path.
    let _ = vernier_core::build_id();
    log::info!(
        "vernier {} — daemon (build {})",
        env!("CARGO_PKG_VERSION"),
        vernier_core::build_id()
    );

    // Race-free singleton claim via flock — must happen before any
    // portal work. If two daemons start simultaneously (e.g. the
    // prefs auto-spawn racing with a fresh launcher click), only one
    // gets the lock; the loser exits before kicking off a screencast
    // handshake that would prompt the user a second time.
    let _daemon_lock = match acquire_daemon_singleton_lock()? {
        Some(f) => f,
        None => {
            log::info!("another vernier daemon is already running; exiting");
            return Ok(());
        }
    };

    // Block SIGTERM/SIGINT process-wide so the dedicated signal
    // thread (spawned later, once `combined_tx` exists) can convert
    // them into a graceful Quit. Must run before any thread spawns —
    // the block is inherited.
    block_quit_signals()?;

    let initial_settings = match Settings::load() {
        Ok(s) => s,
        Err(e) => {
            log::warn!("settings.toml: {e:#}; using defaults");
            Settings::default()
        }
    };
    ensure_first_launch_install();
    apply_autostart(&initial_settings.general).unwrap_or_else(|e| {
        log::warn!("autostart: {e:#}");
    });
    #[cfg(target_os = "linux")]
    warn_missing_external_tools();
    replace_settings(initial_settings.clone());

    let (platform, platform_events) = vernier_platform::init()?;
    // Wrap in Arc so the capture worker thread can hold its own
    // reference. Everything else still goes through &*platform via
    // deref coercion — the trait-object API is unchanged.
    let platform: Arc<dyn Platform> = Arc::from(platform);
    #[cfg(target_os = "macos")]
    if initial_settings.integrations.figma_zoom_correction {
        spawn_focused_app_watcher(Arc::clone(&platform));
    }
    let monitors = platform.monitors()?;
    log::info!("monitors detected: {}", monitors.len());
    for m in &monitors {
        log::info!(
            "  id={:?} name={:?} {}x{}+{},{} scale={}",
            m.id,
            m.name,
            m.bounds.w,
            m.bounds.h,
            m.bounds.x,
            m.bounds.y,
            m.scale_factor
        );
    }

    // The monitor Vernier is working on. It starts as the primary one and
    // follows the pointer each time a measurement starts (see
    // `follow_pointer_monitor`), so despite the name it is not always the
    // primary.
    let mut primary = monitors
        .iter()
        .find(|m| m.is_primary)
        .or_else(|| monitors.first())
        .cloned()
        .context("no monitors available")?;
    set_primary_scale_factor(primary.scale_factor);
    let mut overlay = platform.create_overlay(primary.id)?;
    let mut tray = if !initial_settings.general.hide_tray_icon {
        match platform.create_tray(TrayMenu::minimal("Vernier")) {
            Ok(t) => Some(t),
            Err(e) => {
                log::warn!(
                    "tray icon registration failed: {e:#}. Continuing without a tray; \
                     drive the daemon via the global hotkey or `vernier toggle`."
                );
                None
            }
        }
    } else {
        log::info!("tray icon hidden via settings.general.hide_tray_icon");
        None
    };

    // Toggle hotkey is fully driven by `settings.shortcuts.toggle`.
    // An empty / unparseable string registers nothing — no
    // hardcoded fallback. On Hyprland, any static `bind = …, exec,
    // vernier toggle` in the user's hyprland.conf still fires;
    // we surface a warning so the user knows to clean it up.
    let initial_accel_opt = if initial_settings.shortcuts.toggle.trim().is_empty() {
        log::info!("settings.shortcuts.toggle is empty — no toggle hotkey will be registered");
        None
    } else {
        match Accelerator::parse(&initial_settings.shortcuts.toggle) {
            Some(a) => Some(a),
            None => {
                log::warn!(
                    "could not parse settings.shortcuts.toggle = {:?}; no toggle hotkey will be registered",
                    initial_settings.shortcuts.toggle,
                );
                None
            }
        }
    };
    let on_hyprland = is_hyprland_session();
    if on_hyprland {
        if let Some(path) = static_vernier_bind_in_hypr_config() {
            log::warn!(
                "static `vernier toggle` binding detected in {} — \
                 remove it so the prefs-managed shortcut is the only one",
                path.display(),
            );
        }
    }
    if on_hyprland && initial_settings.integrations.figma_zoom_correction {
        // Active-window watcher backs the Figma plugin integration:
        // we need to know when a Figma tab is focused so we apply
        // the zoom-correction divisor only there.
        spawn_active_window_watcher();
    }
    vernier_platform::figma_bridge::configure(
        initial_settings
            .integrations
            .figma_zoom_correction
            .then_some(initial_settings.integrations.figma_bridge_port),
    );

    let mut current_hotkey: Option<HotkeyId> = None;
    if let Some(accel) = initial_accel_opt {
        if on_hyprland {
            // Clear any stale runtime bind from a previous daemon
            // run before registering — otherwise hyprctl stacks
            // duplicates and a single key press fires `vernier
            // toggle` multiple times, flickering measure mode.
            let _ = unregister_hyprland_toggle(&accel);
            if !register_hyprland_toggle(&accel) {
                log::warn!("hyprctl bind for toggle failed");
            }
            // Keep the bind alive across `hyprctl reload` (which
            // wipes runtime keyword binds) and Hyprland restarts
            // (which spin up a new instance signature). The watcher
            // re-derives the accel from settings each time, so prefs
            // edits are picked up automatically.
            spawn_hyprland_bind_watcher();
        } else {
            current_hotkey = match platform.register_hotkey(accel, "Toggle Vernier") {
                Ok(id) => {
                    log::info!(
                        "global hotkey registered (the user may be prompted by xdg-desktop-portal-hyprland to confirm the binding)"
                    );
                    Some(id)
                }
                Err(e) => {
                    log::warn!(
                        "hotkey registration failed: {e}; falling back to CLI/IPC. \
                         Bind a key in Hyprland: bind = ALT SHIFT, P, exec, vernier toggle"
                    );
                    None
                }
            };
        }
    }
    let mut current_accel: Option<Accelerator> = initial_accel_opt;

    // "Open preferences" hotkey: Cmd+, on macOS (the universal Mac
    // shortcut for app preferences) and Ctrl+, on every other
    // platform. Active ONLY while measure mode is on — registered
    // in toggle_measurement when we enter measure mode and
    // unregistered when we leave. Binding it globally would steal
    // Cmd+, from every other app on macOS (most of them ship a
    // Preferences menu item on that exact shortcut), so the daemon
    // only owns it while it's the user's active tool. Not
    // user-configurable yet — the comma-shortcut convention is
    // strong enough that it doesn't need a setting.
    let prefs_hotkey_accel_str = if cfg!(target_os = "macos") {
        "META+,"
    } else {
        "CTRL+,"
    };
    let prefs_hotkey_accel: Option<Accelerator> = if on_hyprland {
        // Hyprland routes hotkeys through hyprctl, not the
        // platform's register_hotkey. Skip; Hyprland users can
        // bind `vernier prefs` themselves.
        None
    } else {
        Accelerator::parse(prefs_hotkey_accel_str)
    };
    let mut prefs_hotkey: Option<HotkeyId> = None;

    let (combined_tx, combined_rx) = std::sync::mpsc::channel::<MainEvent>();

    // Drain platform events into the combined channel.
    let combined_for_plat = combined_tx.clone();
    std::thread::Builder::new()
        .name("vernier-platform-drain".into())
        .spawn(move || {
            while let Ok(ev) = platform_events.recv() {
                if combined_for_plat.send(MainEvent::Platform(ev)).is_err() {
                    break;
                }
            }
        })?;

    // IPC socket for `vernier toggle` / `vernier quit`. The
    // daemon flock above already guarantees we're the only daemon,
    // so we can unconditionally remove a stale socket file and bind.
    let socket_path = ipc_socket_path()?;
    let _ = std::fs::remove_file(&socket_path);
    let listener = std::os::unix::net::UnixListener::bind(&socket_path)
        .with_context(|| format!("bind ipc socket at {}", socket_path.display()))?;
    log::info!("ipc socket: {}", socket_path.display());

    // Convert SIGTERM/SIGINT into a clean quit through the same
    // event channel the IPC `quit` command uses. Doing this here
    // (after `combined_tx` exists) keeps shutdown ordering identical
    // to a `vernier quit`: the loop breaks, platform drops, the
    // ashpd D-Bus connection closes, xdg-desktop-portal flushes the
    // screencast restore token to its GVariant DB.
    spawn_signal_quit_thread(combined_tx.clone())?;

    let combined_for_ipc = combined_tx.clone();
    std::thread::Builder::new()
        .name("vernier-ipc".into())
        .spawn(move || ipc_loop(listener, combined_for_ipc))?;

    // Poll display geometry every 2s so a runtime scale / resolution
    // change doesn't leave the daemon rendering at stale dimensions.
    spawn_display_poll(&combined_tx);

    log::info!("running. Hotkey toggles measurement; tray Quit or `vernier quit` exits.");

    let mut mode = InteractionMode::Idle;
    // Set when a display change is detected mid-measurement; the
    // overlay surface rebuild is deferred to the next Idle tick so the
    // active HUD isn't yanked away.
    let mut pending_overlay_rebuild = false;
    // Rate-limit overlay redraws driven by pointer-move events. Wayland
    // pointer events arrive at ~120Hz, but committing a fresh wl_buffer
    // that often overwhelms the compositor and gets us disconnected.
    let mut last_hud_redraw = Instant::now() - Duration::from_secs(1);
    // ~120Hz cap. Faster than the typical display refresh, which is
    // intentional during the brief measurement session: we want a fresh
    // frame ready whenever the compositor pulls one. Outside of
    // measurement mode we don't redraw at all.
    const REDRAW_INTERVAL: Duration = HUD_POINTER_REDRAW_INTERVAL;
    // Edge-detection tolerance — discrete levels (Zero / Low / Medium
    // / High) cycled with +/-. Each level maps to a sum-of-channel
    // delta that the edge-detection scan uses to ignore minor color
    // variation.
    let mut tol_level = initial_settings.tolerance.default_level;
    let mut edge_bias = initial_settings.edge_bias.default;
    let mut last_pointer_xy: Option<(f64, f64)> = None;
    // Active toast (centered or bottom-center). While `toast_until` is
    // in the future we keep showing the toast on every redraw and
    // ignore tickless dismissal.
    let mut active_toast: Option<HudToast> = None;
    let mut toast_until: Option<Instant> = None;
    const TOAST_TOLERANCE_MS: u64 = 900;
    const TOAST_SCREENSHOT_MS: u64 = 1200;
    // Copy-to-clipboard toast — lingers longer than the others so
    // there's time to read a multi-line CSS / SASS snippet.
    const TOAST_COPY_MS: u64 = 1800;
    // Reference guides accumulate across keypresses. `pending_guide`
    // is the in-flight BASE axis the next click will stick to the
    // cursor; the effective axis can be flipped by holding SHIFT
    // post-entry (see `effective_pending_axis`). `guides` are
    // committed lines. Once entered, pending mode is sticky: clicks
    // place a guide and stay in pending; ESC exits.
    let mut guides: Vec<Guide> = Vec::new();
    // Which guide(s) captured the leading corner of an in-flight
    // rectangle. Content hugging runs at release, but these locks are
    // applied afterward so a deliberately guide-aligned side remains
    // authoritative instead of jumping inward to nearby content.
    let mut drawing_start_guide_snap = GuidePointSnap::default();
    let mut pending_guide: Option<GuideAxis> = None;
    // Has the user released SHIFT at least once since entering pending
    // mode? Entry via SHIFT+H / SHIFT+V starts with `false` (the trigger
    // is still held); the first release flips this to `true`. After
    // that, holding SHIFT means "flip the axis for the next click".
    // Entries from a shift-less binding start with `true` immediately.
    let mut pending_guide_shift_acked: bool = false;
    // Frozen single-axis measurements. Same lifecycle as `guides`:
    // accumulated with lower-h / lower-v key presses, cleared by Esc.
    let mut stuck_measurements: Vec<StuckMeasurement> = Vec::new();
    // Committed rectangle measurements. Each finished drag pushes
    // here; they all stay visible while new ones get drawn on top.
    // Esc clears the list.
    let mut held_rects: Vec<HeldRect> = Vec::new();
    // Toggled by `x` while measuring — swaps the measurement HUD
    // foreground (axis lines, tick caps, rect borders, stuck pills)
    // from coral red to near-black for the rare cases where red
    // disappears against the underlying UI.
    let mut color_alternate: bool = false;
    // Modifier state — tracked separately from the keysym handler so
    // we know it across non-key events too.
    // Shift held → "alignment crosshair" mode (full-screen axis lines,
    // measurements suppressed). Alt held → "precise" mode: hide the
    // measurement crosshair / pointer so the user can read pixels under
    // the cursor, and skip the snap-to-detected-edge guide placement.
    // (Originally Super, but Hyprland's default `bindm = SUPER` traps
    // the click for `movewindow` before it reaches our layer surface.)
    // Super is still tracked separately so user-configured shortcuts
    // that include SUPER as a modifier still match.
    let mut shift_held: bool = false;
    let mut alt_held: bool = false;
    let mut ctrl_held: bool = false;
    let mut super_held: bool = false;
    // Cached parsed accelerators for the user's configured
    // shortcuts. Refreshed on startup + on each `reload-settings`
    // so a bare keypress can match against the live config rather
    // than against a hardcoded Esc / Shift+R / Enter table.
    let mut shortcut_accels = parse_shortcut_accels(&initial_settings);
    log_shortcut_accels(&shortcut_accels);
    // Crosshair (alignment) mode is "on while the configured modifier
    // is held". Recomputed on every modifier change and on each
    // settings reload so a re-bound modifier takes effect immediately.
    let mut align_mode: bool = false;
    // Index into `guides` of the guide currently being dragged via
    // pointer down on the line — None when not dragging.
    let mut dragging_guide: Option<usize> = None;
    // Index into `guides` of the "last selected" guide for arrow-key
    // nudging. Set when a guide is freshly placed and when a drag
    // ends without deletion. Cleared on remove / clear-all. Arrow
    // keys nudge this guide by 1px (10px with SHIFT) when no held
    // rect is the active target.
    let mut last_selected_guide: Option<usize> = None;
    // When the most-recent arrow-key press nudged a guide (as opposed
    // to a held rect), this records which guide so the repeat-timer
    // NudgeTick events know to keep nudging it. Cleared when a rect
    // nudge takes over or the guide goes away.
    let mut nudge_guide_idx: Option<usize> = None;
    // Stuck-measurement pill drag state. Press over a pill enters
    // tracking mode; release-with-no-movement removes the
    // measurement (the click path), release-with-movement keeps the
    // new offset. `stuck_press_pos` is the cursor position at press
    // time and `stuck_initial_offset` is the pill_offset the
    // measurement had at press, so the running offset is
    // initial + (cursor - press) clamped to ±100 each axis.
    let mut dragging_stuck_pill: Option<usize> = None;
    let mut stuck_press_pos: Option<(f64, f64)> = None;
    let mut stuck_initial_offset: (f64, f64) = (0.0, 0.0);
    // True once a stuck-pill drag has moved past STUCK_DRAG_THRESHOLD
    // since press. While set:
    //  - the pill renders its value (not the × delete indicator), so
    //    we don't flash the value on a click-to-remove that hasn't
    //    actually become a drag yet,
    //  - the system cursor hides, since the pill is now slaved to the
    //    pointer and the cursor itself just gets in the way.
    let mut stuck_pill_drag_committed: bool = false;
    const STUCK_PILL_DRAG_MAX: f64 = 50.0;
    const STUCK_DRAG_THRESHOLD: f64 = 2.0;
    // Cursor position at the press that started a guide drag — used
    // to tell a click (no movement) from a drag on release.
    let mut guide_press_pos: Option<Px> = None;
    // Last single-click on a guide line (idx + time). A second click
    // on the same guide within DOUBLE_CLICK_WINDOW deletes it.
    let mut last_guide_click: Option<(usize, Instant)> = None;
    const GUIDE_DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(400);
    // Currently-held nudge direction (if any) and a generation
    // counter that the spawned timer thread checks before firing.
    // Bumping the generation invalidates the timer for that
    // direction so it stops without needing inter-thread cancel
    // signals.
    let mut active_nudge: Option<(NudgeDir, u64, u32)> = None; // (dir, generation, keysym)
    let mut nudge_generation: u64 = 0;
    // Sticky nudge target — once a rect is "selected" via a nudge
    // press while the cursor was inside it, subsequent nudges
    // (auto-repeat ticks AND fresh presses) keep moving the same
    // rect even if it slides out from under the cursor. The
    // selection releases when the mouse moves ≥ NUDGE_RELEASE_PX
    // from `anchor`, when the rect is removed, or when measure
    // mode exits.
    let mut nudge_selection: Option<NudgeSelection> = None;
    const NUDGE_RELEASE_PX: f64 = 10.0;
    // Shared with the spawned nudge-timer threads. Each thread
    // captures its own assigned generation; on every tick it checks
    // that the atomic still equals it before sending a NudgeTick,
    // so a key-release / new-direction press invalidates the
    // previous thread without an explicit cancel signal.
    let nudge_active_gen = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    const NUDGE_INITIAL_DELAY_MS: u64 = 225;
    const NUDGE_INTERVAL_MS: u64 = 16; // ~60 Hz — matches HUD_REDRAW_INTERVAL
    // Live resize op against a held rect — set on press over an
    // edge/corner, cleared on release.
    let mut resizing: Option<ResizeOp> = None;
    // Debounce for tray-icon Activate. waybar (and some other SNI
    // hosts) fires Activate twice per click — once on press and
    // once on release, both with the same coordinates. Without
    // this guard, every click on the tray icon spawns two prefs
    // windows.
    let mut last_tray_click: Option<Instant> = None;
    const TRAY_CLICK_DEDUPE: Duration = Duration::from_millis(500);
    // Handle to the in-flight prefs subprocess, if any. Tray click
    // toggles it (open if not running, close if running); the
    // OpenPrefs IPC opens-if-closed (no double window when the
    // user runs `vernier` from a terminal while prefs is up).
    let mut prefs_child: Option<std::process::Child> = None;
    // Right-click context menu state. `Some` while open; the renderer
    // reads it to draw the menu, the pointer/keyboard handlers route
    // input to it.
    let mut context_menu: Option<ContextMenuState> = None;
    // Track whether the compositor's theme cursor is currently shown
    // over the overlay. We toggle on hover transitions instead of
    // every frame so set_cursor / set_shape calls don't spam.
    let mut system_pointer_visible: bool = false;
    // True when the cursor sits over an element that responds to a
    // click (the camera-icon pill on a held rect). Drives the macOS
    // pointing-hand cursor so the user gets the standard "this is
    // clickable" affordance instead of the plain arrow.
    let mut pointing_hand_cursor: bool = false;
    // Snapshot taken when measurement mode is entered. Edge detection
    // runs against this frozen frame so the HUD strokes we draw don't
    // appear in subsequent captures (the Wayland screencast portal
    // captures our own overlay surface; without freezing, our own lines
    // would be detected as edges on the next frame).
    let mut frozen_frame: Option<NativeFrame> = None;
    // Live mode only: background-thread screen-capture worker. `Some`
    // when measure mode is ON AND freeze_screen is OFF. The daemon's
    // hot path pulls the latest frame via try_latest_frame() without
    // blocking on `CGWindowListCreateImage`. None means either
    // measure mode is off or freeze is on (capture is a one-shot in
    // freeze mode, not a stream).
    let mut capture_worker: Option<CaptureWorker> = None;
    let mut companion_lease = CompanionLease::default();
    let mut prepared_activations = PreparedActivationStore::default();
    let mut parked_content: std::collections::HashMap<String, ParkedContent> =
        std::collections::HashMap::new();

    // Run where a measurement is about to start from idle. A macro, not a
    // closure, because the state it touches is borrowed again by the code
    // around each use.
    macro_rules! follow_pointer {
        () => {
            if matches!(mode, InteractionMode::Idle)
                && follow_pointer_monitor(
                    &platform,
                    ActiveScreen {
                        monitor: &mut primary,
                        overlay: &mut overlay,
                        held_rects: &mut held_rects,
                        guides: &mut guides,
                        stuck_measurements: &mut stuck_measurements,
                        parked: &mut parked_content,
                        pointer: OverlayPointerMemory {
                            system_pointer_visible: &mut system_pointer_visible,
                            pointing_hand_cursor: &mut pointing_hand_cursor,
                        },
                    },
                )
            {
                // Everything below described the screen just left: a frame
                // pinned for it, a selection among its guides, the last
                // pointer position on it, and a rebuild owed to its overlay.
                prepared_activations.invalidate();
                nudge_selection = None;
                last_selected_guide = None;
                last_pointer_xy = None;
                pending_overlay_rebuild = false;
            }
        };
    }

    while let Ok(event) = combined_rx.recv() {
        match event {
            MainEvent::Platform(PlatformEvent::TrayMenuActivated { id }) if id == "quit" => {
                log::info!("quit requested via tray");
                break;
            }
            MainEvent::Platform(PlatformEvent::TrayMenuActivated { id })
                if id == "toggle_overlay" =>
            {
                // Wipe transient state so an explicit toggle doesn't
                // leave us in a pending-guide limbo.
                pending_guide = None;
                pending_guide_shift_acked = false;
                follow_pointer!();
                toggle_measurement(
                    &mut MeasureSession {
                        mode: &mut mode,
                        overlay: &mut overlay,
                        platform: &platform,
                        monitor: primary.id,
                        frozen_frame: &mut frozen_frame,
                        capture_worker: &mut capture_worker,
                        prefs_hotkey: &mut prefs_hotkey,
                        prepared_activations: &mut prepared_activations,
                    },
                    MeasurementView {
                        held_rects: &held_rects,
                        guides: &guides,
                        stuck_measurements: &stuck_measurements,
                    },
                    color_alternate,
                    prefs_hotkey_accel,
                );
            }
            MainEvent::Platform(PlatformEvent::TrayMenuActivated { id }) if id == "open_prefs" => {
                ensure_prefs_window(&mut prefs_child);
            }
            MainEvent::Platform(PlatformEvent::TrayMenuActivated { id }) => {
                log::info!("unhandled tray menu id: {id}");
            }
            MainEvent::Platform(PlatformEvent::HotkeyPressed(id)) if prefs_hotkey == Some(id) => {
                // Cmd+, (Ctrl+, elsewhere) — universal "open
                // preferences" shortcut. Treat it as an explicit exit
                // from measurement mode: save persisted content,
                // wipe held rects / guides / stuck so the user lands
                // on a clean prefs window with no leftover overlay,
                // then surface prefs.
                log::info!("prefs hotkey: clearing state and opening prefs");
                if let Err(e) = save_session(&held_rects, &guides, &stuck_measurements) {
                    log::warn!("save session before prefs hotkey: {e:#}");
                }
                pending_guide = None;
                pending_guide_shift_acked = false;
                nudge_selection = None;
                last_selected_guide = None;
                active_toast = None;
                toast_until = None;
                held_rects.clear();
                guides.clear();
                stuck_measurements.clear();
                if !matches!(mode, InteractionMode::Idle) {
                    // In measure mode → toggle off. With the vecs
                    // cleared above, toggle_measurement takes the
                    // clean-hide branch and the overlay disappears.
                    toggle_measurement(
                        &mut MeasureSession {
                            mode: &mut mode,
                            overlay: &mut overlay,
                            platform: &platform,
                            monitor: primary.id,
                            frozen_frame: &mut frozen_frame,
                            capture_worker: &mut capture_worker,
                            prefs_hotkey: &mut prefs_hotkey,
                            prepared_activations: &mut prepared_activations,
                        },
                        MeasurementView {
                            held_rects: &held_rects,
                            guides: &guides,
                            stuck_measurements: &stuck_measurements,
                        },
                        color_alternate,
                        prefs_hotkey_accel,
                    );
                } else {
                    // Already idle but the overlay may still be in
                    // passthrough mode showing previously-persisted
                    // rects/guides/stuck. Force the overlay closed so
                    // the cleared state is visible immediately.
                    overlay.set_background_frame(None);
                    overlay.hide();
                    overlay.set_hud(None);
                }
                ensure_prefs_window(&mut prefs_child);
            }
            MainEvent::Platform(PlatformEvent::HotkeyPressed(_)) => {
                // Same reset as the tray toggle path — explicit
                // toggle is the user's "get me out of any sub-mode".
                pending_guide = None;
                pending_guide_shift_acked = false;
                follow_pointer!();
                toggle_measurement(
                    &mut MeasureSession {
                        mode: &mut mode,
                        overlay: &mut overlay,
                        platform: &platform,
                        monitor: primary.id,
                        frozen_frame: &mut frozen_frame,
                        capture_worker: &mut capture_worker,
                        prefs_hotkey: &mut prefs_hotkey,
                        prepared_activations: &mut prepared_activations,
                    },
                    MeasurementView {
                        held_rects: &held_rects,
                        guides: &guides,
                        stuck_measurements: &stuck_measurements,
                    },
                    color_alternate,
                    prefs_hotkey_accel,
                );
            }
            MainEvent::Platform(PlatformEvent::TrayIconLeftClicked { .. }) => {
                let now = Instant::now();
                if last_tray_click
                    .map(|t| now.duration_since(t) < TRAY_CLICK_DEDUPE)
                    .unwrap_or(false)
                {
                    log::debug!("tray click within dedupe window — ignoring duplicate");
                    continue;
                }
                last_tray_click = Some(now);
                toggle_prefs_window(&mut prefs_child);
            }
            MainEvent::Platform(PlatformEvent::PointerEnter { x, y, .. })
            | MainEvent::Platform(PlatformEvent::PointerMove {
                monitor: _, x, y, ..
            }) => {
                let cursor_px = Px::new(x as i32, y as i32);
                update_cursor_in_mode(&mut mode, cursor_px);
                last_pointer_xy = Some((x, y));
                // Release a sticky nudge selection once the user
                // has actively moved the mouse — small jitter
                // shouldn't drop it, but a real cursor move
                // (≥ NUDGE_RELEASE_PX) means the user is choosing
                // a new target.
                if let Some(sel) = nudge_selection {
                    let dx = x - sel.anchor.0;
                    let dy = y - sel.anchor.1;
                    if (dx * dx + dy * dy).sqrt() >= NUDGE_RELEASE_PX {
                        nudge_selection = None;
                    }
                }
                // Context menu open → only update its hover row and
                // refresh; suppress the regular crosshair / drag /
                // resize logic until the menu closes.
                if context_menu.is_some() {
                    if !system_pointer_visible {
                        overlay.set_system_pointer_visible(true);
                        system_pointer_visible = true;
                    }
                    if pointing_hand_cursor {
                        overlay.set_pointing_hand_cursor(false);
                        pointing_hand_cursor = false;
                    }
                    let new_hovered = context_menu
                        .as_ref()
                        .and_then(|m| menu_hit_row(m.origin, MENU_ITEMS, (x, y)));
                    let needs_redraw = context_menu
                        .as_ref()
                        .map(|m| m.hovered != new_hovered)
                        .unwrap_or(false);
                    if let Some(m) = context_menu.as_mut() {
                        m.hovered = new_hovered;
                    }
                    if needs_redraw && last_hud_redraw.elapsed() >= REDRAW_INTERVAL {
                        last_hud_redraw = Instant::now();
                        refresh_frame_if_live(capture_worker.as_ref(), &mut frozen_frame);
                        let toast = current_toast(&active_toast, toast_until);
                        refresh_hud(
                            &mut overlay,
                            &HudScene {
                                mode: &mode,
                                frozen_frame: frozen_frame.as_ref(),
                                measurements: MeasurementView {
                                    held_rects: &held_rects,
                                    guides: &guides,
                                    stuck_measurements: &stuck_measurements,
                                },
                                pending_guide,
                                toast,
                                tolerance: current_tol_value(tol_level),
                                bias: edge_bias,
                                screen: ScreenSize {
                                    w: primary.bounds.w as i32,
                                    h: primary.bounds.h as i32,
                                },
                                flags: HudFlags {
                                    color_alternate,
                                    align_mode,
                                    alt_held,
                                    stuck_drag_committed: stuck_pill_drag_committed,
                                },
                                resize_handle: None,
                                context_menu: context_menu.as_ref(),
                            },
                            x,
                            y,
                        );
                    }
                    continue;
                }
                // While dragging a guide, every pointer-move slides
                // it to the new cursor position on its free axis.
                if let Some(idx) = dragging_guide {
                    if let Some(g) = guides.get_mut(idx) {
                        g.position = match g.axis {
                            GuideAxis::Horizontal => y as i32,
                            GuideAxis::Vertical => x as i32,
                        };
                    }
                }
                // While dragging a stuck-measurement pill, each move
                // updates the pill's offset relative to the press.
                // Clamped to ±STUCK_PILL_DRAG_MAX in each axis so it
                // can't be flung off-screen.
                if let Some(idx) = dragging_stuck_pill {
                    if let (Some(press), Some(m)) =
                        (stuck_press_pos, stuck_measurements.get_mut(idx))
                    {
                        let raw_dx = stuck_initial_offset.0 + (x - press.0);
                        let raw_dy = stuck_initial_offset.1 + (y - press.1);
                        m.pill_offset = (
                            raw_dx.clamp(-STUCK_PILL_DRAG_MAX, STUCK_PILL_DRAG_MAX),
                            raw_dy.clamp(-STUCK_PILL_DRAG_MAX, STUCK_PILL_DRAG_MAX),
                        );
                        // First motion past the click/drag threshold
                        // "commits" the drag: the renderer switches
                        // from × back to the value text, the OS
                        // cursor hides, and the compositor confines
                        // the pointer to a 100×100-px box around the
                        // press point so the cursor physically stops
                        // at the same bound the pill_offset clamps to.
                        if !stuck_pill_drag_committed
                            && ((x - press.0).abs() > STUCK_DRAG_THRESHOLD
                                || (y - press.1).abs() > STUCK_DRAG_THRESHOLD)
                        {
                            stuck_pill_drag_committed = true;
                            // Center the confine region on the press
                            // point, but shift it by the pre-existing
                            // pill_offset so the cursor's reachable
                            // range mirrors the pill's ±50 clamp from
                            // its default anchor.
                            let rx = (press.0 - STUCK_PILL_DRAG_MAX - stuck_initial_offset.0)
                                .round() as i32;
                            let ry = (press.1 - STUCK_PILL_DRAG_MAX - stuck_initial_offset.1)
                                .round() as i32;
                            let side = (2.0 * STUCK_PILL_DRAG_MAX) as i32;
                            overlay.confine_pointer(rx, ry, side, side);
                        }
                    }
                }
                if let Some(op) = resizing.as_mut() {
                    if let Some(rect) = held_rects.get_mut(op.rect_idx) {
                        apply_resize(rect, op, (x, y), &guides, alt_held);
                    }
                }
                if last_hud_redraw.elapsed() >= REDRAW_INTERVAL {
                    last_hud_redraw = Instant::now();
                    refresh_frame_if_live(capture_worker.as_ref(), &mut frozen_frame);
                    // Active resize wins; otherwise compute the
                    // handle the cursor is hovering on any held rect.
                    let active_handle = resizing.map(|op| op.effective_handle).or_else(|| {
                        held_rects.iter().find_map(|r| {
                            let rs = Px::new(r.rect_start.0 as i32, r.rect_start.1 as i32);
                            let re = Px::new(r.rect_end.0 as i32, r.rect_end.1 as i32);
                            if cursor_over_pill(cursor_px, rs, re) {
                                None
                            } else {
                                cursor_over_rect_handle(cursor_px, rs, re)
                            }
                        })
                    });
                    // Toggle the compositor's theme cursor on/off
                    // whenever the hover state crosses the "system
                    // pointer" boundary.
                    let want = want_system_pointer(
                        cursor_px,
                        MeasurementView {
                            held_rects: &held_rects,
                            guides: &guides,
                            stuck_measurements: &stuck_measurements,
                        },
                        ScreenSize {
                            w: primary.bounds.w as i32,
                            h: primary.bounds.h as i32,
                        },
                        PointerGate {
                            pending_guide,
                            dragging_guide,
                            resizing,
                            resize_handle: active_handle,
                            menu_open: context_menu.is_some(),
                            alt_held,
                            stuck_drag_committed: stuck_pill_drag_committed,
                        },
                    );
                    if want != system_pointer_visible {
                        overlay.set_system_pointer_visible(want);
                        system_pointer_visible = want;
                    }
                    let want_hand = want && cursor_over_any_camera_pill(cursor_px, &held_rects);
                    if want_hand != pointing_hand_cursor {
                        overlay.set_pointing_hand_cursor(want_hand);
                        pointing_hand_cursor = want_hand;
                    }
                    let toast = current_toast(&active_toast, toast_until);
                    refresh_hud(
                        &mut overlay,
                        &HudScene {
                            mode: &mode,
                            frozen_frame: frozen_frame.as_ref(),
                            measurements: MeasurementView {
                                held_rects: &held_rects,
                                guides: &guides,
                                stuck_measurements: &stuck_measurements,
                            },
                            pending_guide,
                            toast,
                            tolerance: current_tol_value(tol_level),
                            bias: edge_bias,
                            screen: ScreenSize {
                                w: primary.bounds.w as i32,
                                h: primary.bounds.h as i32,
                            },
                            flags: HudFlags {
                                color_alternate,
                                align_mode,
                                alt_held,
                                stuck_drag_committed: stuck_pill_drag_committed,
                            },
                            resize_handle: active_handle,
                            context_menu: context_menu.as_ref(),
                        },
                        x,
                        y,
                    );
                }
            }
            MainEvent::Platform(PlatformEvent::PointerButton {
                button,
                pressed,
                x,
                y,
                ..
            }) => {
                // Right-click toggles the floating context menu. An
                // active drag / resize blocks it (don't disrupt
                // in-flight gestures).
                if button == BTN_RIGHT {
                    if !pressed {
                        continue;
                    }
                    if dragging_guide.is_some() || resizing.is_some() {
                        continue;
                    }
                    if context_menu.is_some() {
                        context_menu = None;
                    } else {
                        // Cancel any pending guide placement so we
                        // don't end up with both UI states fighting
                        // for the next click.
                        pending_guide = None;
                        pending_guide_shift_acked = false;
                        let menu_h = menu_content_height_logical(MENU_ITEMS);
                        // Anchor the menu so it doesn't overlap the
                        // crosshair: 10 logical px right of the
                        // vertical axis line and below the horizontal
                        // one.
                        const MENU_CURSOR_GAP: f64 = 10.0;
                        let mut ox = x + MENU_CURSOR_GAP;
                        let mut oy = y + MENU_CURSOR_GAP;
                        ox = ox
                            .min(primary.bounds.w as f64 - MENU_WIDTH_LOGICAL - 1.0)
                            .max(0.0);
                        oy = oy.min(primary.bounds.h as f64 - menu_h - 1.0).max(0.0);
                        let hovered = menu_hit_row((ox, oy), MENU_ITEMS, (x, y));
                        context_menu = Some(ContextMenuState {
                            origin: (ox, oy),
                            cursor_at_open: (x, y),
                            hovered,
                        });
                        // Force the system arrow on so the user has a
                        // visible pointer to click rows with — the
                        // next PointerMove will recompute when needed.
                        if !system_pointer_visible {
                            overlay.set_system_pointer_visible(true);
                            system_pointer_visible = true;
                        }
                        if pointing_hand_cursor {
                            overlay.set_pointing_hand_cursor(false);
                            pointing_hand_cursor = false;
                        }
                        log::info!("context menu opened at ({:.0},{:.0})", ox, oy);
                    }
                    last_hud_redraw = Instant::now();
                    let toast = current_toast(&active_toast, toast_until);
                    refresh_hud(
                        &mut overlay,
                        &HudScene {
                            mode: &mode,
                            frozen_frame: frozen_frame.as_ref(),
                            measurements: MeasurementView {
                                held_rects: &held_rects,
                                guides: &guides,
                                stuck_measurements: &stuck_measurements,
                            },
                            pending_guide,
                            toast,
                            tolerance: current_tol_value(tol_level),
                            bias: edge_bias,
                            screen: ScreenSize {
                                w: primary.bounds.w as i32,
                                h: primary.bounds.h as i32,
                            },
                            flags: HudFlags {
                                color_alternate,
                                align_mode,
                                alt_held,
                                stuck_drag_committed: stuck_pill_drag_committed,
                            },
                            resize_handle: None,
                            context_menu: context_menu.as_ref(),
                        },
                        x,
                        y,
                    );
                    continue;
                }
                // While the context menu is open, BTN_LEFT routes to
                // the menu — dispatch the hovered row, or close if
                // the click landed outside the menu bounds.
                if button == BTN_LEFT && context_menu.is_some() {
                    if !pressed {
                        // Absorb release so the underlying click logic
                        // doesn't fire after a row was dispatched.
                        continue;
                    }
                    let (origin, hit) = {
                        let m = context_menu.as_ref().unwrap();
                        (m.origin, menu_hit_row(m.origin, MENU_ITEMS, (x, y)))
                    };
                    let action = hit.map(|i| MENU_ITEMS[i].action);
                    let _was_inside = menu_contains(origin, MENU_ITEMS, (x, y));
                    context_menu = None;
                    if let Some(action) = action {
                        match action {
                            MenuAction::AddHorizontalGuide => {
                                pending_guide = Some(GuideAxis::Horizontal);
                                log::info!("guide pending: Horizontal (menu)");
                            }
                            MenuAction::AddVerticalGuide => {
                                pending_guide = Some(GuideAxis::Vertical);
                                log::info!("guide pending: Vertical (menu)");
                            }
                            MenuAction::HoldHorizontalDistance => {
                                if let Some((cx, cy)) = last_pointer_xy {
                                    let edges = edges_for_hud(
                                        frozen_frame.as_ref(),
                                        cx,
                                        cy,
                                        current_tol_value(tol_level),
                                        edge_bias,
                                        &guides,
                                        &held_rects,
                                    );
                                    let m = freeze_axis_measurement(
                                        GuideAxis::Horizontal,
                                        cx,
                                        cy,
                                        &edges,
                                        primary.bounds.w,
                                        primary.bounds.h,
                                        color_alternate,
                                    );
                                    stuck_measurements.push(m);
                                }
                            }
                            MenuAction::HoldVerticalDistance => {
                                if let Some((cx, cy)) = last_pointer_xy {
                                    let edges = edges_for_hud(
                                        frozen_frame.as_ref(),
                                        cx,
                                        cy,
                                        current_tol_value(tol_level),
                                        edge_bias,
                                        &guides,
                                        &held_rects,
                                    );
                                    let m = freeze_axis_measurement(
                                        GuideAxis::Vertical,
                                        cx,
                                        cy,
                                        &edges,
                                        primary.bounds.w,
                                        primary.bounds.h,
                                        color_alternate,
                                    );
                                    stuck_measurements.push(m);
                                }
                            }
                            MenuAction::OpenScreenshotTool => {
                                do_take_normal_screenshot(
                                    &mut MeasureSession {
                                        mode: &mut mode,
                                        overlay: &mut overlay,
                                        platform: &platform,
                                        monitor: primary.id,
                                        frozen_frame: &mut frozen_frame,
                                        capture_worker: &mut capture_worker,
                                        prefs_hotkey: &mut prefs_hotkey,
                                        prepared_activations: &mut prepared_activations,
                                    },
                                    &mut SessionContent {
                                        held_rects: &mut held_rects,
                                        guides: &mut guides,
                                        stuck_measurements: &mut stuck_measurements,
                                        nudge_selection: &mut nudge_selection,
                                        last_selected_guide: &mut last_selected_guide,
                                        pending_guide: &mut pending_guide,
                                        pending_guide_shift_acked: &mut pending_guide_shift_acked,
                                        active_toast: &mut active_toast,
                                        toast_until: &mut toast_until,
                                    },
                                    color_alternate,
                                    prefs_hotkey_accel,
                                );
                            }
                            MenuAction::EnterBackgroundMode => {
                                log::info!("entering background mode (toggle off)");
                                toggle_measurement(
                                    &mut MeasureSession {
                                        mode: &mut mode,
                                        overlay: &mut overlay,
                                        platform: &platform,
                                        monitor: primary.id,
                                        frozen_frame: &mut frozen_frame,
                                        capture_worker: &mut capture_worker,
                                        prefs_hotkey: &mut prefs_hotkey,
                                        prepared_activations: &mut prepared_activations,
                                    },
                                    MeasurementView {
                                        held_rects: &held_rects,
                                        guides: &guides,
                                        stuck_measurements: &stuck_measurements,
                                    },
                                    color_alternate,
                                    prefs_hotkey_accel,
                                );
                            }
                            MenuAction::RestoreLastSession => {
                                let toast_text = match load_session() {
                                    Some((r, g, s)) => {
                                        log::info!(
                                            "session restored (menu): {} rect(s), {} guide(s), {} stuck",
                                            r.len(),
                                            g.len(),
                                            s.len(),
                                        );
                                        held_rects = r;
                                        nudge_selection = None;
                                        guides = g;
                                        stuck_measurements = s;
                                        "Session restored".to_string()
                                    }
                                    None => {
                                        log::info!("no saved session to restore");
                                        "No previous session".to_string()
                                    }
                                };
                                active_toast = Some(HudToast { text: toast_text });
                                toast_until = Some(
                                    Instant::now() + Duration::from_millis(TOAST_TOLERANCE_MS),
                                );
                                spawn_toast_timer(
                                    &combined_tx,
                                    Duration::from_millis(TOAST_TOLERANCE_MS),
                                    false,
                                );
                            }
                            MenuAction::OpenPrefs => {
                                log::info!(
                                    "preferences (menu) — clearing all drawings + exiting measure \
                                     mode + opening prefs"
                                );
                                // The user wants a clean transition into
                                // prefs: drop every drawing (held rects,
                                // guides, stuck measurements) so the
                                // overlay isn't left in passthrough with
                                // stale content, then exit measure mode,
                                // then spawn / activate the prefs window.
                                pending_guide = None;
                                pending_guide_shift_acked = false;
                                held_rects.clear();
                                guides.clear();
                                stuck_measurements.clear();
                                nudge_selection = None;
                                last_selected_guide = None;
                                if !matches!(mode, InteractionMode::Idle) {
                                    toggle_measurement(
                                        &mut MeasureSession {
                                            mode: &mut mode,
                                            overlay: &mut overlay,
                                            platform: &platform,
                                            monitor: primary.id,
                                            frozen_frame: &mut frozen_frame,
                                            capture_worker: &mut capture_worker,
                                            prefs_hotkey: &mut prefs_hotkey,
                                            prepared_activations: &mut prepared_activations,
                                        },
                                        MeasurementView {
                                            held_rects: &held_rects,
                                            guides: &guides,
                                            stuck_measurements: &stuck_measurements,
                                        },
                                        color_alternate,
                                        prefs_hotkey_accel,
                                    );
                                }
                                ensure_prefs_window(&mut prefs_child);
                                focus_prefs_window(prefs_child.as_ref());
                            }
                            MenuAction::ClearAll => {
                                log::info!("clear all (menu)");
                                guides.clear();
                                stuck_measurements.clear();
                                held_rects.clear();
                                nudge_selection = None;
                                last_selected_guide = None;
                            }
                            MenuAction::CloseVernier => {
                                log::info!("close requested via context menu");
                                break;
                            }
                        }
                    }
                    last_hud_redraw = Instant::now();
                    let toast = current_toast(&active_toast, toast_until);
                    refresh_hud(
                        &mut overlay,
                        &HudScene {
                            mode: &mode,
                            frozen_frame: frozen_frame.as_ref(),
                            measurements: MeasurementView {
                                held_rects: &held_rects,
                                guides: &guides,
                                stuck_measurements: &stuck_measurements,
                            },
                            pending_guide,
                            toast,
                            tolerance: current_tol_value(tol_level),
                            bias: edge_bias,
                            screen: ScreenSize {
                                w: primary.bounds.w as i32,
                                h: primary.bounds.h as i32,
                            },
                            flags: HudFlags {
                                color_alternate,
                                align_mode,
                                alt_held,
                                stuck_drag_committed: stuck_pill_drag_committed,
                            },
                            resize_handle: None,
                            context_menu: context_menu.as_ref(),
                        },
                        x,
                        y,
                    );
                    continue;
                }
                if button == BTN_LEFT {
                    let cursor_px = Px::new(x as i32, y as i32);
                    // Release ends a resize first if one is active —
                    // before falling through to other release paths.
                    if !pressed && resizing.is_some() {
                        log::info!("resize released");
                        let mut op = resizing.take().unwrap();
                        // Snap only the side(s) the handle dragged
                        // back to the nearest content boundary.
                        // snap_shrink_resize samples bg from outside
                        // the un-moved corner so the algorithm stays
                        // stable across repeated resizes (the rect's
                        // own top-left can land inside content after
                        // a few iterations and would otherwise pin
                        // the wrong reference color).
                        if let Some(rect) = held_rects.get_mut(op.rect_idx) {
                            // Apply the release coordinate too: a button
                            // event need not be preceded by a final motion
                            // event, and this also records the exact guide
                            // provenance for the release position.
                            apply_resize(rect, &mut op, (x, y), &guides, alt_held);
                            if !alt_held {
                                let lo_x = rect.rect_start.0.min(rect.rect_end.0);
                                let hi_x = rect.rect_start.0.max(rect.rect_end.0);
                                let lo_y = rect.rect_start.1.min(rect.rect_end.1);
                                let hi_y = rect.rect_start.1.max(rect.rect_end.1);
                                let (snapped_lo, snapped_hi, snapped_bounds) =
                                    apply_guide_locks_to_snapped_rect(
                                        snap_shrink_resize(
                                            frozen_frame.as_ref(),
                                            (lo_x, lo_y),
                                            (hi_x, hi_y),
                                            op.effective_handle,
                                            current_tol_value(tol_level),
                                            edge_bias,
                                            rect.bounds_phys,
                                        ),
                                        op.guide_locks,
                                        frozen_frame.as_ref(),
                                    );
                                rect.rect_start = snapped_lo;
                                rect.rect_end = snapped_hi;
                                rect.bounds_phys = snapped_bounds;
                            }
                        }
                        last_hud_redraw = Instant::now();
                        let toast = current_toast(&active_toast, toast_until);
                        refresh_hud(
                            &mut overlay,
                            &HudScene {
                                mode: &mode,
                                frozen_frame: frozen_frame.as_ref(),
                                measurements: MeasurementView {
                                    held_rects: &held_rects,
                                    guides: &guides,
                                    stuck_measurements: &stuck_measurements,
                                },
                                pending_guide,
                                toast,
                                tolerance: current_tol_value(tol_level),
                                bias: edge_bias,
                                screen: ScreenSize {
                                    w: primary.bounds.w as i32,
                                    h: primary.bounds.h as i32,
                                },
                                flags: HudFlags {
                                    color_alternate,
                                    align_mode,
                                    alt_held,
                                    stuck_drag_committed: stuck_pill_drag_committed,
                                },
                                resize_handle: None,
                                context_menu: context_menu.as_ref(),
                            },
                            x,
                            y,
                        );
                        continue;
                    }
                    // Release ends a stuck-pill drag if one is active.
                    // No movement → click → remove the measurement.
                    // Movement → keep the new pill_offset (already
                    // updated by PointerMove handler above).
                    if !pressed && dragging_stuck_pill.is_some() {
                        let idx = dragging_stuck_pill.take().unwrap();
                        let press_pos = stuck_press_pos.take();
                        let was_click = press_pos
                            .map(|(px, py)| (x - px).abs() <= 2.0 && (y - py).abs() <= 2.0)
                            .unwrap_or(false);
                        if was_click {
                            if idx < stuck_measurements.len() {
                                log::info!("removing stuck measurement at idx {idx} (click)");
                                stuck_measurements.remove(idx);
                            }
                        } else {
                            log::info!("stuck pill drag released at idx {idx} (offset kept)");
                        }
                        stuck_initial_offset = (0.0, 0.0);
                        if stuck_pill_drag_committed {
                            overlay.release_pointer_confine();
                        }
                        stuck_pill_drag_committed = false;
                        last_hud_redraw = Instant::now();
                        let toast = current_toast(&active_toast, toast_until);
                        refresh_hud(
                            &mut overlay,
                            &HudScene {
                                mode: &mode,
                                frozen_frame: frozen_frame.as_ref(),
                                measurements: MeasurementView {
                                    held_rects: &held_rects,
                                    guides: &guides,
                                    stuck_measurements: &stuck_measurements,
                                },
                                pending_guide,
                                toast,
                                tolerance: current_tol_value(tol_level),
                                bias: edge_bias,
                                screen: ScreenSize {
                                    w: primary.bounds.w as i32,
                                    h: primary.bounds.h as i32,
                                },
                                flags: HudFlags {
                                    color_alternate,
                                    align_mode,
                                    alt_held,
                                    stuck_drag_committed: stuck_pill_drag_committed,
                                },
                                resize_handle: None,
                                context_menu: context_menu.as_ref(),
                            },
                            x,
                            y,
                        );
                        continue;
                    }
                    // Press over a stuck-measurement pill → start a
                    // pill drag (click without movement will remove
                    // it on release; movement repositions the pill
                    // up to ±100 logical px in each axis).
                    if pressed {
                        let stuck_bboxes = vernier_platform::placement::stuck_pill_bboxes(
                            &stuck_measurements,
                            &held_rects,
                            &current_measurement_format(),
                            primary.bounds.w as f64,
                            primary.bounds.h as f64,
                        );
                        if let Some(idx) = stuck_bboxes
                            .iter()
                            .position(|b| cursor_over_stuck_pill_at(cursor_px, *b))
                        {
                            log::info!("stuck pill press at idx {idx}");
                            dragging_stuck_pill = Some(idx);
                            stuck_press_pos = Some((x, y));
                            stuck_initial_offset = stuck_measurements[idx].pill_offset;
                            continue;
                        }
                    }
                    // Release ends a guide drag if one is active.
                    if !pressed && dragging_guide.is_some() {
                        let idx = dragging_guide.take().unwrap();
                        let press_pos = guide_press_pos.take();
                        // A press+release with virtually no cursor
                        // movement counts as a "click" — track it for
                        // double-click-to-delete. A real drag wipes
                        // any pending click instead.
                        let was_click = press_pos
                            .map(|p| {
                                (cursor_px.x - p.x).abs() <= 2 && (cursor_px.y - p.y).abs() <= 2
                            })
                            .unwrap_or(false);
                        let mut deleted = false;
                        if was_click {
                            let now = Instant::now();
                            if let Some((last_idx, last_t)) = last_guide_click {
                                if last_idx == idx
                                    && now.duration_since(last_t) <= GUIDE_DOUBLE_CLICK_WINDOW
                                {
                                    log::info!("double-click on guide {idx} — removing");
                                    if idx < guides.len() {
                                        guides.remove(idx);
                                    }
                                    if last_selected_guide == Some(idx) {
                                        last_selected_guide = None;
                                    } else if let Some(sel) = last_selected_guide {
                                        if sel > idx {
                                            last_selected_guide = Some(sel - 1);
                                        }
                                    }
                                    last_guide_click = None;
                                    deleted = true;
                                }
                            }
                            if !deleted {
                                last_guide_click = Some((idx, now));
                            }
                        } else {
                            last_guide_click = None;
                        }
                        if !deleted {
                            // Either a real drag (move) or a single
                            // click — both count as "interacting with
                            // this guide", so it becomes the
                            // arrow-key nudge target.
                            last_selected_guide = Some(idx);
                            log::info!("guide drag released at idx {idx}");
                        }
                        last_hud_redraw = Instant::now();
                        let toast = current_toast(&active_toast, toast_until);
                        refresh_hud(
                            &mut overlay,
                            &HudScene {
                                mode: &mode,
                                frozen_frame: frozen_frame.as_ref(),
                                measurements: MeasurementView {
                                    held_rects: &held_rects,
                                    guides: &guides,
                                    stuck_measurements: &stuck_measurements,
                                },
                                pending_guide,
                                toast,
                                tolerance: current_tol_value(tol_level),
                                bias: edge_bias,
                                screen: ScreenSize {
                                    w: primary.bounds.w as i32,
                                    h: primary.bounds.h as i32,
                                },
                                flags: HudFlags {
                                    color_alternate,
                                    align_mode,
                                    alt_held,
                                    stuck_drag_committed: stuck_pill_drag_committed,
                                },
                                resize_handle: None,
                                context_menu: context_menu.as_ref(),
                            },
                            x,
                            y,
                        );
                        continue;
                    }
                    // Press on a guide × badge → remove that guide.
                    // Press on a guide line (anywhere else) → start
                    // dragging it. Both checks happen BEFORE the
                    // pending-placement / rect-drag paths.
                    if pressed {
                        let screen_w = primary.bounds.w as i32;
                        let screen_h = primary.bounds.h as i32;
                        if let Some(idx) = guides.iter().position(|g| {
                            cursor_over_guide_x_badge(cursor_px, g, screen_w, screen_h)
                        }) {
                            log::info!("removing guide {idx} via X badge");
                            guides.remove(idx);
                            if last_selected_guide == Some(idx) {
                                last_selected_guide = None;
                            } else if let Some(sel) = last_selected_guide {
                                if sel > idx {
                                    last_selected_guide = Some(sel - 1);
                                }
                            }
                            last_hud_redraw = Instant::now();
                            let toast = current_toast(&active_toast, toast_until);
                            refresh_hud(
                                &mut overlay,
                                &HudScene {
                                    mode: &mode,
                                    frozen_frame: frozen_frame.as_ref(),
                                    measurements: MeasurementView {
                                        held_rects: &held_rects,
                                        guides: &guides,
                                        stuck_measurements: &stuck_measurements,
                                    },
                                    pending_guide,
                                    toast,
                                    tolerance: current_tol_value(tol_level),
                                    bias: edge_bias,
                                    screen: ScreenSize {
                                        w: primary.bounds.w as i32,
                                        h: primary.bounds.h as i32,
                                    },
                                    flags: HudFlags {
                                        color_alternate,
                                        align_mode,
                                        alt_held,
                                        stuck_drag_committed: stuck_pill_drag_committed,
                                    },
                                    resize_handle: None,
                                    context_menu: context_menu.as_ref(),
                                },
                                x,
                                y,
                            );
                            continue;
                        }
                        if let Some(idx) = guides
                            .iter()
                            .position(|g| cursor_over_guide_line(cursor_px, g))
                        {
                            log::info!("guide drag started at idx {idx}");
                            dragging_guide = Some(idx);
                            guide_press_pos = Some(cursor_px);
                            last_hud_redraw = Instant::now();
                            let toast = current_toast(&active_toast, toast_until);
                            refresh_hud(
                                &mut overlay,
                                &HudScene {
                                    mode: &mode,
                                    frozen_frame: frozen_frame.as_ref(),
                                    measurements: MeasurementView {
                                        held_rects: &held_rects,
                                        guides: &guides,
                                        stuck_measurements: &stuck_measurements,
                                    },
                                    pending_guide,
                                    toast,
                                    tolerance: current_tol_value(tol_level),
                                    bias: edge_bias,
                                    screen: ScreenSize {
                                        w: primary.bounds.w as i32,
                                        h: primary.bounds.h as i32,
                                    },
                                    flags: HudFlags {
                                        color_alternate,
                                        align_mode,
                                        alt_held,
                                        stuck_drag_committed: stuck_pill_drag_committed,
                                    },
                                    resize_handle: None,
                                    context_menu: context_menu.as_ref(),
                                },
                                x,
                                y,
                            );
                            continue;
                        }
                    }
                    // Press on a held rect's edge or corner (and not
                    // on its W×H pill) starts a resize drag — which
                    // pre-empts both the rect-interior remove path
                    // and the new-drag path.
                    if pressed && pending_guide.is_none() {
                        let mut started_resize = false;
                        for (idx, rect) in held_rects.iter().enumerate() {
                            let rs = Px::new(rect.rect_start.0 as i32, rect.rect_start.1 as i32);
                            let re = Px::new(rect.rect_end.0 as i32, rect.rect_end.1 as i32);
                            if cursor_over_pill(cursor_px, rs, re) {
                                continue;
                            }
                            if let Some(handle) = cursor_over_rect_handle(cursor_px, rs, re) {
                                resizing = Some(ResizeOp {
                                    rect_idx: idx,
                                    handle,
                                    effective_handle: handle,
                                    initial_start: rect.rect_start,
                                    initial_end: rect.rect_end,
                                    initial_bounds_phys: rect.bounds_phys,
                                    initial_cursor: (x, y),
                                    guide_locks: GuideSideLocks::default(),
                                });
                                log::info!("resize start: rect={idx} handle={:?}", handle);
                                started_resize = true;
                                break;
                            }
                        }
                        if started_resize {
                            last_hud_redraw = Instant::now();
                            let toast = current_toast(&active_toast, toast_until);
                            refresh_hud(
                                &mut overlay,
                                &HudScene {
                                    mode: &mode,
                                    frozen_frame: frozen_frame.as_ref(),
                                    measurements: MeasurementView {
                                        held_rects: &held_rects,
                                        guides: &guides,
                                        stuck_measurements: &stuck_measurements,
                                    },
                                    pending_guide,
                                    toast,
                                    tolerance: current_tol_value(tol_level),
                                    bias: edge_bias,
                                    screen: ScreenSize {
                                        w: primary.bounds.w as i32,
                                        h: primary.bounds.h as i32,
                                    },
                                    flags: HudFlags {
                                        color_alternate,
                                        align_mode,
                                        alt_held,
                                        stuck_drag_committed: stuck_pill_drag_committed,
                                    },
                                    resize_handle: None,
                                    context_menu: context_menu.as_ref(),
                                },
                                x,
                                y,
                            );
                            continue;
                        }
                    }
                    // While a guide is pending placement, the next
                    // press sticks it at the cursor instead of
                    // starting a measurement drag. Pending mode is
                    // sticky — the click places a guide but leaves
                    // pending_guide set so the user can drop several
                    // (and toggle axis via SHIFT). ESC exits.
                    if pressed {
                        if let Some(axis) = pending_guide {
                            // Use the snapped position (matches what
                            // the user saw under the move cursor),
                            // unless Alt is held for free-place.
                            let position = if alt_held {
                                match axis {
                                    GuideAxis::Horizontal => y as i32,
                                    GuideAxis::Vertical => x as i32,
                                }
                            } else {
                                let edges = edges_for_hud(
                                    frozen_frame.as_ref(),
                                    x,
                                    y,
                                    current_tol_value(tol_level),
                                    edge_bias,
                                    &guides,
                                    &held_rects,
                                );
                                match axis {
                                    GuideAxis::Horizontal => {
                                        snap_to_nearest_y_edge(y, &edges) as i32
                                    }
                                    GuideAxis::Vertical => snap_to_nearest_x_edge(x, &edges) as i32,
                                }
                            };
                            guides.push(Guide {
                                axis,
                                position,
                                color_alternate,
                                hovered: false,
                            });
                            last_selected_guide = Some(guides.len() - 1);
                            log::info!("guide stuck: {:?} @ {}", axis, position);
                            last_hud_redraw = Instant::now();
                            let toast = current_toast(&active_toast, toast_until);
                            refresh_hud(
                                &mut overlay,
                                &HudScene {
                                    mode: &mode,
                                    frozen_frame: frozen_frame.as_ref(),
                                    measurements: MeasurementView {
                                        held_rects: &held_rects,
                                        guides: &guides,
                                        stuck_measurements: &stuck_measurements,
                                    },
                                    pending_guide,
                                    toast,
                                    tolerance: current_tol_value(tol_level),
                                    bias: edge_bias,
                                    screen: ScreenSize {
                                        w: primary.bounds.w as i32,
                                        h: primary.bounds.h as i32,
                                    },
                                    flags: HudFlags {
                                        color_alternate,
                                        align_mode,
                                        alt_held,
                                        stuck_drag_committed: stuck_pill_drag_committed,
                                    },
                                    resize_handle: None,
                                    context_menu: context_menu.as_ref(),
                                },
                                x,
                                y,
                            );
                            continue;
                        }
                    }
                    let outcome = handle_pointer_button(
                        &mut mode,
                        &mut overlay,
                        pressed,
                        (x, y),
                        CaptureFrame {
                            frozen_frame: frozen_frame.as_ref(),
                            tolerance: current_tol_value(tol_level),
                            bias: edge_bias,
                        },
                        &mut MeasurementEdit {
                            guides: &mut guides,
                            stuck_measurements: &mut stuck_measurements,
                            held_rects: &mut held_rects,
                            nudge_selection: &mut nudge_selection,
                            drawing_start_guide_snap: &mut drawing_start_guide_snap,
                        },
                        PointerButtonFlags {
                            color_alternate,
                            alt_held,
                        },
                    );
                    // Press / release can change the cursor-over-rect
                    // state without a subsequent PointerMove (e.g. drag
                    // completes inside the just-drawn rect — the user
                    // expects the system arrow to appear immediately
                    // even if they don't wiggle the mouse). The
                    // throttled redraw block below only fires from
                    // PointerMove, so the system-pointer toggle has to
                    // run here too.
                    {
                        let cursor_px = Px::new(x as i32, y as i32);
                        let active_handle = resizing.map(|op| op.effective_handle).or_else(|| {
                            held_rects.iter().find_map(|r| {
                                let rs = Px::new(r.rect_start.0 as i32, r.rect_start.1 as i32);
                                let re = Px::new(r.rect_end.0 as i32, r.rect_end.1 as i32);
                                if cursor_over_pill(cursor_px, rs, re) {
                                    None
                                } else {
                                    cursor_over_rect_handle(cursor_px, rs, re)
                                }
                            })
                        });
                        let want = want_system_pointer(
                            cursor_px,
                            MeasurementView {
                                held_rects: &held_rects,
                                guides: &guides,
                                stuck_measurements: &stuck_measurements,
                            },
                            ScreenSize {
                                w: primary.bounds.w as i32,
                                h: primary.bounds.h as i32,
                            },
                            PointerGate {
                                pending_guide,
                                dragging_guide,
                                resizing,
                                resize_handle: active_handle,
                                menu_open: context_menu.is_some(),
                                alt_held,
                                stuck_drag_committed: stuck_pill_drag_committed,
                            },
                        );
                        if want != system_pointer_visible {
                            overlay.set_system_pointer_visible(want);
                            system_pointer_visible = want;
                        }
                        let want_hand = want && cursor_over_any_camera_pill(cursor_px, &held_rects);
                        if want_hand != pointing_hand_cursor {
                            overlay.set_pointing_hand_cursor(want_hand);
                            pointing_hand_cursor = want_hand;
                        }
                    }
                    last_hud_redraw = Instant::now();
                    if let ButtonOutcome::ScreenshotPillClicked { rs, re } = outcome {
                        // Hide Vernier's overlay before capture. grim
                        // reads layer-shell surfaces too, so the
                        // camera-pill icon AND the surface's background
                        // tint (a subtle blue) would otherwise show up
                        // in the output. `overlay.hide()` paints fully
                        // transparent (vs. `set_hud(None)` which falls
                        // through to drawing the bare tint and causes
                        // the blue flash). Surface stays mapped so we
                        // can re-show it after the capture without a
                        // full reconfig round-trip.
                        overlay.hide();
                        // Wait long enough for the compositor to commit
                        // the transparent surface before grim samples
                        // the framebuffer. ~150ms is a safe single-
                        // vsync margin on Hyprland.
                        std::thread::sleep(std::time::Duration::from_millis(150));
                        #[cfg(target_os = "macos")]
                        let shot_outcome = take_held_screenshot_via_screencapture(rs, re);
                        #[cfg(not(target_os = "macos"))]
                        let shot_outcome = take_held_screenshot_via_grim(rs, re);
                        let handed_off = match shot_outcome {
                            Ok(o) => matches!(o, CaptureOutcome::HandedOff),
                            Err(e) => {
                                log::error!("screenshot failed: {e:#}");
                                false
                            }
                        };
                        if handed_off {
                            // Handoff path: the external annotation app
                            // (Satty etc.) is now opening with the
                            // captured PNG. Persist the session, wipe
                            // every held rect / guide / stuck so a
                            // later toggle-on starts clean, and drop
                            // out of measure mode so the user can
                            // focus on the annotator without our
                            // overlay's content lingering on screen.
                            // Mirrors the Esc clear-and-hide path.
                            log::info!(
                                "handoff complete — clearing {} rect(s), {} guide(s), {} stuck",
                                held_rects.len(),
                                guides.len(),
                                stuck_measurements.len(),
                            );
                            if let Err(e) = save_session(&held_rects, &guides, &stuck_measurements)
                            {
                                log::warn!("save session: {e:#}");
                            }
                            held_rects.clear();
                            nudge_selection = None;
                            last_selected_guide = None;
                            guides.clear();
                            stuck_measurements.clear();
                            pending_guide = None;
                            pending_guide_shift_acked = false;
                            active_toast = None;
                            toast_until = None;
                            toggle_measurement(
                                &mut MeasureSession {
                                    mode: &mut mode,
                                    overlay: &mut overlay,
                                    platform: &platform,
                                    monitor: primary.id,
                                    frozen_frame: &mut frozen_frame,
                                    capture_worker: &mut capture_worker,
                                    prefs_hotkey: &mut prefs_hotkey,
                                    prepared_activations: &mut prepared_activations,
                                },
                                MeasurementView {
                                    held_rects: &held_rects,
                                    guides: &guides,
                                    stuck_measurements: &stuck_measurements,
                                },
                                color_alternate,
                                prefs_hotkey_accel,
                            );
                        } else {
                            // Local-save path: stay in measure mode so
                            // the user can re-shoot the same region
                            // (or any other held rect) without
                            // re-toggling. Toast just confirms the
                            // capture; it elapses without exiting
                            // measure mode.
                            let toast = HudToast {
                                text: "Screenshot taken".into(),
                            };
                            active_toast = Some(toast.clone());
                            toast_until =
                                Some(Instant::now() + Duration::from_millis(TOAST_SCREENSHOT_MS));
                            spawn_toast_timer(
                                &combined_tx,
                                Duration::from_millis(TOAST_SCREENSHOT_MS),
                                false,
                            );
                            let toast_ref = current_toast(&active_toast, toast_until);
                            // Re-set the HUD first, *then* show the
                            // overlay. `set_hud` is a no-op redraw while
                            // visible_intent is false (set by our
                            // earlier `overlay.hide()`); calling `show`
                            // after that flips visible_intent back on
                            // and paints the new HUD in one frame.
                            // Doing it the other way around would
                            // briefly repaint the *old* HUD (camera
                            // pill still over the rect) before the
                            // toast version lands.
                            refresh_hud(
                                &mut overlay,
                                &HudScene {
                                    mode: &mode,
                                    frozen_frame: frozen_frame.as_ref(),
                                    measurements: MeasurementView {
                                        held_rects: &held_rects,
                                        guides: &guides,
                                        stuck_measurements: &stuck_measurements,
                                    },
                                    pending_guide,
                                    toast: toast_ref,
                                    tolerance: current_tol_value(tol_level),
                                    bias: edge_bias,
                                    screen: ScreenSize {
                                        w: primary.bounds.w as i32,
                                        h: primary.bounds.h as i32,
                                    },
                                    flags: HudFlags {
                                        color_alternate,
                                        align_mode,
                                        alt_held,
                                        stuck_drag_committed: stuck_pill_drag_committed,
                                    },
                                    resize_handle: None,
                                    context_menu: context_menu.as_ref(),
                                },
                                x,
                                y,
                            );
                            overlay.show();
                        }
                    } else {
                        // Push the latest HUD now so removals (held
                        // rect / guide / stuck) and other state
                        // changes appear immediately, without the
                        // user having to nudge the mouse to trigger
                        // the next redraw.
                        let toast = current_toast(&active_toast, toast_until);
                        refresh_hud(
                            &mut overlay,
                            &HudScene {
                                mode: &mode,
                                frozen_frame: frozen_frame.as_ref(),
                                measurements: MeasurementView {
                                    held_rects: &held_rects,
                                    guides: &guides,
                                    stuck_measurements: &stuck_measurements,
                                },
                                pending_guide,
                                toast,
                                tolerance: current_tol_value(tol_level),
                                bias: edge_bias,
                                screen: ScreenSize {
                                    w: primary.bounds.w as i32,
                                    h: primary.bounds.h as i32,
                                },
                                flags: HudFlags {
                                    color_alternate,
                                    align_mode,
                                    alt_held,
                                    stuck_drag_committed: stuck_pill_drag_committed,
                                },
                                resize_handle: None,
                                context_menu: context_menu.as_ref(),
                            },
                            x,
                            y,
                        );
                    }
                }
            }
            MainEvent::Platform(PlatformEvent::PointerLeave { .. }) => {}
            MainEvent::Platform(PlatformEvent::KeyboardKey {
                keysym,
                pressed,
                is_repeat,
                ..
            }) => {
                log::debug!(
                    "key event: keysym=0x{:x} pressed={} repeat={}",
                    keysym,
                    pressed,
                    is_repeat
                );
                // Track modifiers regardless of mode so they're
                // current when the next non-modifier action fires.
                let is_shift = keysym == 0xffe1 || keysym == 0xffe2;
                let is_super = keysym == 0xffeb || keysym == 0xffec;
                let is_ctrl = keysym == 0xffe3 || keysym == 0xffe4;
                let is_alt = keysym == 0xffe9 || keysym == 0xffea;
                if is_shift || is_ctrl || is_alt || is_super {
                    let shift_was = shift_held;
                    let alt_was = alt_held;
                    if is_shift {
                        shift_held = pressed;
                    }
                    if is_ctrl {
                        ctrl_held = pressed;
                    }
                    if is_alt {
                        alt_held = pressed;
                    }
                    if is_super {
                        super_held = pressed;
                    }
                    // First SHIFT release after entering pending guide
                    // mode "acknowledges" the trigger keypress — from
                    // here on, each SHIFT press toggles the pending
                    // axis (latching). The release-after-trigger gate
                    // keeps the keypress that started pending mode
                    // (e.g. SHIFT+H) from immediately flipping itself.
                    if pending_guide.is_some()
                        && !pending_guide_shift_acked
                        && shift_was
                        && !shift_held
                    {
                        pending_guide_shift_acked = true;
                    }
                    // Latching axis toggle: rising edge of SHIFT while
                    // acknowledged flips the pending guide axis in
                    // place — the user can drop a horizontal guide,
                    // tap SHIFT, drop a vertical one, etc.
                    let shift_pressed_edge = !shift_was && shift_held;
                    let pending_flipped =
                        pending_guide.is_some() && pending_guide_shift_acked && shift_pressed_edge;
                    if pending_flipped {
                        pending_guide = pending_guide.map(flip_axis);
                        log::info!("guide toggled via SHIFT: now {:?}", pending_guide);
                    }
                    let new_align = shortcut_accels
                        .crosshair
                        .map(|m| modifier_held(m, shift_held, ctrl_held, alt_held, super_held))
                        .unwrap_or(false);
                    let align_changed = new_align != align_mode;
                    // Repaint as soon as ALT toggles so the
                    // momentary cursor-hide kicks in / clears without
                    // waiting for the next PointerMove. Also flip the
                    // system pointer right here, since
                    // `want_system_pointer` is otherwise only
                    // re-evaluated on pointer events.
                    let alt_changed = alt_was != alt_held;
                    if align_changed {
                        align_mode = new_align;
                    }
                    if (align_changed || alt_changed || pending_flipped)
                        && !matches!(mode, InteractionMode::Idle)
                    {
                        if let Some((px_x, px_y)) = last_pointer_xy {
                            if alt_changed {
                                let cursor_px = Px::new(px_x as i32, px_y as i32);
                                let active_handle =
                                    resizing.map(|op| op.effective_handle).or_else(|| {
                                        held_rects.iter().find_map(|r| {
                                            let rs = Px::new(
                                                r.rect_start.0 as i32,
                                                r.rect_start.1 as i32,
                                            );
                                            let re =
                                                Px::new(r.rect_end.0 as i32, r.rect_end.1 as i32);
                                            if cursor_over_pill(cursor_px, rs, re) {
                                                None
                                            } else {
                                                cursor_over_rect_handle(cursor_px, rs, re)
                                            }
                                        })
                                    });
                                let want = want_system_pointer(
                                    cursor_px,
                                    MeasurementView {
                                        held_rects: &held_rects,
                                        guides: &guides,
                                        stuck_measurements: &stuck_measurements,
                                    },
                                    ScreenSize {
                                        w: primary.bounds.w as i32,
                                        h: primary.bounds.h as i32,
                                    },
                                    PointerGate {
                                        pending_guide,
                                        dragging_guide,
                                        resizing,
                                        resize_handle: active_handle,
                                        menu_open: context_menu.is_some(),
                                        alt_held,
                                        stuck_drag_committed: stuck_pill_drag_committed,
                                    },
                                );
                                if want != system_pointer_visible {
                                    overlay.set_system_pointer_visible(want);
                                    system_pointer_visible = want;
                                }
                                let want_hand =
                                    want && cursor_over_any_camera_pill(cursor_px, &held_rects);
                                if want_hand != pointing_hand_cursor {
                                    overlay.set_pointing_hand_cursor(want_hand);
                                    pointing_hand_cursor = want_hand;
                                }
                            }
                            last_hud_redraw = Instant::now();
                            let toast = current_toast(&active_toast, toast_until);
                            refresh_hud(
                                &mut overlay,
                                &HudScene {
                                    mode: &mode,
                                    frozen_frame: frozen_frame.as_ref(),
                                    measurements: MeasurementView {
                                        held_rects: &held_rects,
                                        guides: &guides,
                                        stuck_measurements: &stuck_measurements,
                                    },
                                    pending_guide,
                                    toast,
                                    tolerance: current_tol_value(tol_level),
                                    bias: edge_bias,
                                    screen: ScreenSize {
                                        w: primary.bounds.w as i32,
                                        h: primary.bounds.h as i32,
                                    },
                                    flags: HudFlags {
                                        color_alternate,
                                        align_mode,
                                        alt_held,
                                        stuck_drag_committed: stuck_pill_drag_committed,
                                    },
                                    resize_handle: None,
                                    context_menu: context_menu.as_ref(),
                                },
                                px_x,
                                px_y,
                            );
                        }
                    }
                    continue;
                }
                let pressed_accel =
                    xkb_to_accelerator(keysym, shift_held, ctrl_held, alt_held, super_held);
                // Auto-repeat events (key held down): only allow
                // through for nudge and tolerance ±. Every other
                // shortcut is one-shot — letting repeats fire
                // would, e.g., make a held Esc instantly trigger
                // the clear-and-hide double-tap.
                if is_repeat
                    && matches_nudge(&pressed_accel, &shortcut_accels).is_none()
                    && pressed_accel != shortcut_accels.tolerance_up
                    && pressed_accel != shortcut_accels.tolerance_down
                {
                    continue;
                }
                // Release of the active nudge key cancels the
                // auto-repeat timer thread by invalidating its
                // generation.
                if !pressed {
                    if let Some((_, _, active_keysym)) = active_nudge {
                        if active_keysym == keysym {
                            nudge_active_gen.store(0, std::sync::atomic::Ordering::Relaxed);
                            active_nudge = None;
                        }
                    }
                }
                if !pressed || matches!(mode, InteractionMode::Idle) {
                    // Idle daemon ignores non-modifier keyboard;
                    // the layer surface doesn't even hold focus then.
                } else if context_menu.is_some() {
                    // Context menu absorbs keyboard input — only Esc
                    // closes it. Other keys are ignored so the menu
                    // doesn't fire surprise side-actions.
                    if keysym == 0xff1b {
                        log::info!("context menu closed via Esc");
                        context_menu = None;
                        if let Some((x, y)) = last_pointer_xy {
                            last_hud_redraw = Instant::now();
                            let toast = current_toast(&active_toast, toast_until);
                            refresh_hud(
                                &mut overlay,
                                &HudScene {
                                    mode: &mode,
                                    frozen_frame: frozen_frame.as_ref(),
                                    measurements: MeasurementView {
                                        held_rects: &held_rects,
                                        guides: &guides,
                                        stuck_measurements: &stuck_measurements,
                                    },
                                    pending_guide,
                                    toast,
                                    tolerance: current_tol_value(tol_level),
                                    bias: edge_bias,
                                    screen: ScreenSize {
                                        w: primary.bounds.w as i32,
                                        h: primary.bounds.h as i32,
                                    },
                                    flags: HudFlags {
                                        color_alternate,
                                        align_mode,
                                        alt_held,
                                        stuck_drag_committed: stuck_pill_drag_committed,
                                    },
                                    resize_handle: None,
                                    context_menu: context_menu.as_ref(),
                                },
                                x,
                                y,
                            );
                        }
                    }
                } else if ctrl_held && keysym == 0x002c {
                    log::info!("prefs hotkey → opening prefs");
                    // If a measurement is in progress, exit it cleanly
                    // before the prefs window opens. Otherwise the user
                    // is left with the overlay grabbing the cursor /
                    // keyboard while they're trying to interact with
                    // prefs — a frustrating modal lockout. The
                    // `toggle_measurement` call below the matches!
                    // check handles every state (Hover, Drawing, Held)
                    // by transitioning to Idle.
                    if !matches!(mode, InteractionMode::Idle) {
                        pending_guide = None;
                        pending_guide_shift_acked = false;
                        toggle_measurement(
                            &mut MeasureSession {
                                mode: &mut mode,
                                overlay: &mut overlay,
                                platform: &platform,
                                monitor: primary.id,
                                frozen_frame: &mut frozen_frame,
                                capture_worker: &mut capture_worker,
                                prefs_hotkey: &mut prefs_hotkey,
                                prepared_activations: &mut prepared_activations,
                            },
                            MeasurementView {
                                held_rects: &held_rects,
                                guides: &guides,
                                stuck_measurements: &stuck_measurements,
                            },
                            color_alternate,
                            prefs_hotkey_accel,
                        );
                    }
                    ensure_prefs_window(&mut prefs_child);
                } else if pressed_accel.is_some()
                    && pressed_accel == shortcut_accels.clear_and_hide
                    && pending_guide.is_some()
                {
                    // ESC while a guide is pending: leave guide mode
                    // (clear the pending axis), but DON'T enter the
                    // clear-and-hide flow. Guide mode is sticky for
                    // multi-guide placement; ESC is the single exit.
                    log::info!("guide pending: exit (Esc)");
                    pending_guide = None;
                    pending_guide_shift_acked = false;
                    if let Some((x, y)) = last_pointer_xy {
                        last_hud_redraw = Instant::now();
                        let toast = current_toast(&active_toast, toast_until);
                        refresh_hud(
                            &mut overlay,
                            &HudScene {
                                mode: &mode,
                                frozen_frame: frozen_frame.as_ref(),
                                measurements: MeasurementView {
                                    held_rects: &held_rects,
                                    guides: &guides,
                                    stuck_measurements: &stuck_measurements,
                                },
                                pending_guide,
                                toast,
                                tolerance: current_tol_value(tol_level),
                                bias: edge_bias,
                                screen: ScreenSize {
                                    w: primary.bounds.w as i32,
                                    h: primary.bounds.h as i32,
                                },
                                flags: HudFlags {
                                    color_alternate,
                                    align_mode,
                                    alt_held,
                                    stuck_drag_committed: stuck_pill_drag_committed,
                                },
                                resize_handle: None,
                                context_menu: context_menu.as_ref(),
                            },
                            x,
                            y,
                        );
                    }
                } else if pressed_accel.is_some() && pressed_accel == shortcut_accels.clear_and_exit
                {
                    // Configured clear-and-exit shortcut (default
                    // Ctrl+F): wipe every held rect, guide, and stuck
                    // measurement and leave measure mode.
                    // Caught while the overlay still holds the
                    // keyboard, so it's a plain single press — the
                    // deliberate multi-key combo is what keeps it from
                    // being an accidental wipe.
                    if let Err(e) = save_session(&held_rects, &guides, &stuck_measurements) {
                        log::warn!("save session: {e:#}");
                    }
                    log::info!(
                        "clear-and-exit — clearing {} rect(s), {} guide(s), \
                         {} stuck",
                        held_rects.len(),
                        guides.len(),
                        stuck_measurements.len(),
                    );
                    held_rects.clear();
                    guides.clear();
                    stuck_measurements.clear();
                    nudge_selection = None;
                    last_selected_guide = None;
                    pending_guide = None;
                    pending_guide_shift_acked = false;
                    active_toast = None;
                    toast_until = None;
                    toggle_measurement(
                        &mut MeasureSession {
                            mode: &mut mode,
                            overlay: &mut overlay,
                            platform: &platform,
                            monitor: primary.id,
                            frozen_frame: &mut frozen_frame,
                            capture_worker: &mut capture_worker,
                            prefs_hotkey: &mut prefs_hotkey,
                            prepared_activations: &mut prepared_activations,
                        },
                        MeasurementView {
                            held_rects: &held_rects,
                            guides: &guides,
                            stuck_measurements: &stuck_measurements,
                        },
                        color_alternate,
                        prefs_hotkey_accel,
                    );
                } else if pressed_accel.is_some() && pressed_accel == shortcut_accels.clear_and_hide
                {
                    // Configured exit shortcut (default Esc): leave
                    // measure mode in a single press. Held content is
                    // preserved — `toggle_measurement` keeps held
                    // rects / guides / stuck measurements visible in
                    // passthrough mode — so an accidental press can
                    // never wipe a session. Clearing is an explicit
                    // action via the right-click "Clear" menu item.
                    if let Err(e) = save_session(&held_rects, &guides, &stuck_measurements) {
                        log::warn!("save session: {e:#}");
                    }
                    log::info!("exit shortcut — leaving measure mode");
                    pending_guide = None;
                    pending_guide_shift_acked = false;
                    nudge_selection = None;
                    last_selected_guide = None;
                    active_toast = None;
                    toast_until = None;
                    toggle_measurement(
                        &mut MeasureSession {
                            mode: &mut mode,
                            overlay: &mut overlay,
                            platform: &platform,
                            monitor: primary.id,
                            frozen_frame: &mut frozen_frame,
                            capture_worker: &mut capture_worker,
                            prefs_hotkey: &mut prefs_hotkey,
                            prepared_activations: &mut prepared_activations,
                        },
                        MeasurementView {
                            held_rects: &held_rects,
                            guides: &guides,
                            stuck_measurements: &stuck_measurements,
                        },
                        color_alternate,
                        prefs_hotkey_accel,
                    );
                } else if pressed_accel.is_some()
                    && (pressed_accel == shortcut_accels.guide_horizontal
                        || pressed_accel == shortcut_accels.guide_vertical)
                {
                    // Configured guide-placement shortcuts (default
                    // SHIFT+H = horizontal, SHIFT+V = vertical). The
                    // overlay enters "pending guide" mode and sticks
                    // it on each click — sticky, ESC to exit. Holding
                    // SHIFT (after the trigger is released) flips the
                    // axis for the next click.
                    let axis = if pressed_accel == shortcut_accels.guide_vertical {
                        GuideAxis::Vertical
                    } else {
                        GuideAxis::Horizontal
                    };
                    pending_guide = Some(axis);
                    // If SHIFT was the trigger (the default binds use
                    // SHIFT+H / SHIFT+V), wait for it to be released
                    // before treating SHIFT as the axis-flip modifier.
                    // Otherwise the trigger keypress would immediately
                    // flip the axis on itself.
                    pending_guide_shift_acked = !shift_held;
                    log::info!("guide pending: {:?} (click to stick, Esc to exit)", axis);
                    if let Some((x, y)) = last_pointer_xy {
                        last_hud_redraw = Instant::now();
                        let toast = current_toast(&active_toast, toast_until);
                        refresh_hud(
                            &mut overlay,
                            &HudScene {
                                mode: &mode,
                                frozen_frame: frozen_frame.as_ref(),
                                measurements: MeasurementView {
                                    held_rects: &held_rects,
                                    guides: &guides,
                                    stuck_measurements: &stuck_measurements,
                                },
                                pending_guide,
                                toast,
                                tolerance: current_tol_value(tol_level),
                                bias: edge_bias,
                                screen: ScreenSize {
                                    w: primary.bounds.w as i32,
                                    h: primary.bounds.h as i32,
                                },
                                flags: HudFlags {
                                    color_alternate,
                                    align_mode,
                                    alt_held,
                                    stuck_drag_committed: stuck_pill_drag_committed,
                                },
                                resize_handle: None,
                                context_menu: context_menu.as_ref(),
                            },
                            x,
                            y,
                        );
                    }
                } else if pressed_accel.is_some() && pressed_accel == shortcut_accels.color_toggle {
                    // Configured color-toggle shortcut (default `X`).
                    // Swaps the live HUD foreground (and pending
                    // guide preview) between primary and alternate.
                    // Already-placed rects / stucks / guides keep
                    // whichever color they had at placement.
                    color_alternate = !color_alternate;
                    log::info!(
                        "color_alternate → {}",
                        if color_alternate { "black" } else { "red" }
                    );
                    if let Some((x, y)) = last_pointer_xy {
                        last_hud_redraw = Instant::now();
                        let toast = current_toast(&active_toast, toast_until);
                        refresh_hud(
                            &mut overlay,
                            &HudScene {
                                mode: &mode,
                                frozen_frame: frozen_frame.as_ref(),
                                measurements: MeasurementView {
                                    held_rects: &held_rects,
                                    guides: &guides,
                                    stuck_measurements: &stuck_measurements,
                                },
                                pending_guide,
                                toast,
                                tolerance: current_tol_value(tol_level),
                                bias: edge_bias,
                                screen: ScreenSize {
                                    w: primary.bounds.w as i32,
                                    h: primary.bounds.h as i32,
                                },
                                flags: HudFlags {
                                    color_alternate,
                                    align_mode,
                                    alt_held,
                                    stuck_drag_committed: stuck_pill_drag_committed,
                                },
                                resize_handle: None,
                                context_menu: context_menu.as_ref(),
                            },
                            x,
                            y,
                        );
                    }
                } else if pressed_accel.is_some()
                    && (pressed_accel == shortcut_accels.stuck_horizontal
                        || pressed_accel == shortcut_accels.stuck_vertical)
                {
                    // Configured stuck-axis shortcuts (default `H` =
                    // horizontal, `V` = vertical). Freezes the current
                    // crosshair's extent in that axis with the pixel
                    // value pinned.
                    if let Some((x, y)) = last_pointer_xy {
                        let axis = if pressed_accel == shortcut_accels.stuck_vertical {
                            GuideAxis::Vertical
                        } else {
                            GuideAxis::Horizontal
                        };
                        let edges = edges_for_hud(
                            frozen_frame.as_ref(),
                            x,
                            y,
                            current_tol_value(tol_level),
                            edge_bias,
                            &guides,
                            &held_rects,
                        );
                        let measurement = freeze_axis_measurement(
                            axis,
                            x,
                            y,
                            &edges,
                            primary.bounds.w,
                            primary.bounds.h,
                            color_alternate,
                        );
                        log::info!(
                            "stuck {:?} measurement: {} px @ {}",
                            axis,
                            (measurement.end - measurement.start).abs(),
                            measurement.at,
                        );
                        stuck_measurements.push(measurement);
                        last_hud_redraw = Instant::now();
                        let toast = current_toast(&active_toast, toast_until);
                        refresh_hud(
                            &mut overlay,
                            &HudScene {
                                mode: &mode,
                                frozen_frame: frozen_frame.as_ref(),
                                measurements: MeasurementView {
                                    held_rects: &held_rects,
                                    guides: &guides,
                                    stuck_measurements: &stuck_measurements,
                                },
                                pending_guide,
                                toast,
                                tolerance: current_tol_value(tol_level),
                                bias: edge_bias,
                                screen: ScreenSize {
                                    w: primary.bounds.w as i32,
                                    h: primary.bounds.h as i32,
                                },
                                flags: HudFlags {
                                    color_alternate,
                                    align_mode,
                                    alt_held,
                                    stuck_drag_committed: stuck_pill_drag_committed,
                                },
                                resize_handle: None,
                                context_menu: context_menu.as_ref(),
                            },
                            x,
                            y,
                        );
                    }
                } else if pressed_accel.is_some() && pressed_accel == shortcut_accels.tolerance_up {
                    tol_level = tol_level.higher();
                    log::info!(
                        "tolerance → {} ({})",
                        tol_level.label(),
                        current_tol_value(tol_level)
                    );
                    let toast = HudToast {
                        text: format!("Tolerance: {}", tol_level.label()),
                    };
                    active_toast = Some(toast);
                    toast_until = Some(Instant::now() + Duration::from_millis(TOAST_TOLERANCE_MS));
                    spawn_toast_timer(
                        &combined_tx,
                        Duration::from_millis(TOAST_TOLERANCE_MS),
                        false,
                    );
                    if let Some((x, y)) = last_pointer_xy {
                        last_hud_redraw = Instant::now();
                        let toast = current_toast(&active_toast, toast_until);
                        refresh_hud(
                            &mut overlay,
                            &HudScene {
                                mode: &mode,
                                frozen_frame: frozen_frame.as_ref(),
                                measurements: MeasurementView {
                                    held_rects: &held_rects,
                                    guides: &guides,
                                    stuck_measurements: &stuck_measurements,
                                },
                                pending_guide,
                                toast,
                                tolerance: current_tol_value(tol_level),
                                bias: edge_bias,
                                screen: ScreenSize {
                                    w: primary.bounds.w as i32,
                                    h: primary.bounds.h as i32,
                                },
                                flags: HudFlags {
                                    color_alternate,
                                    align_mode,
                                    alt_held,
                                    stuck_drag_committed: stuck_pill_drag_committed,
                                },
                                resize_handle: None,
                                context_menu: context_menu.as_ref(),
                            },
                            x,
                            y,
                        );
                    }
                } else if pressed_accel.is_some() && pressed_accel == shortcut_accels.tolerance_down
                {
                    tol_level = tol_level.lower();
                    log::info!(
                        "tolerance → {} ({})",
                        tol_level.label(),
                        current_tol_value(tol_level)
                    );
                    let toast = HudToast {
                        text: format!("Tolerance: {}", tol_level.label()),
                    };
                    active_toast = Some(toast);
                    toast_until = Some(Instant::now() + Duration::from_millis(TOAST_TOLERANCE_MS));
                    spawn_toast_timer(
                        &combined_tx,
                        Duration::from_millis(TOAST_TOLERANCE_MS),
                        false,
                    );
                    if let Some((x, y)) = last_pointer_xy {
                        last_hud_redraw = Instant::now();
                        let toast = current_toast(&active_toast, toast_until);
                        refresh_hud(
                            &mut overlay,
                            &HudScene {
                                mode: &mode,
                                frozen_frame: frozen_frame.as_ref(),
                                measurements: MeasurementView {
                                    held_rects: &held_rects,
                                    guides: &guides,
                                    stuck_measurements: &stuck_measurements,
                                },
                                pending_guide,
                                toast,
                                tolerance: current_tol_value(tol_level),
                                bias: edge_bias,
                                screen: ScreenSize {
                                    w: primary.bounds.w as i32,
                                    h: primary.bounds.h as i32,
                                },
                                flags: HudFlags {
                                    color_alternate,
                                    align_mode,
                                    alt_held,
                                    stuck_drag_committed: stuck_pill_drag_committed,
                                },
                                resize_handle: None,
                                context_menu: context_menu.as_ref(),
                            },
                            x,
                            y,
                        );
                    }
                } else if pressed_accel.is_some() && pressed_accel == shortcut_accels.bias_cycle {
                    edge_bias = edge_bias.cycle();
                    log::info!("edge bias → {}", edge_bias.label());
                    let toast = HudToast {
                        text: format!("Edge bias: {}", edge_bias.label()),
                    };
                    active_toast = Some(toast);
                    toast_until = Some(Instant::now() + Duration::from_millis(TOAST_TOLERANCE_MS));
                    spawn_toast_timer(
                        &combined_tx,
                        Duration::from_millis(TOAST_TOLERANCE_MS),
                        false,
                    );
                    if let Some((x, y)) = last_pointer_xy {
                        last_hud_redraw = Instant::now();
                        let toast = current_toast(&active_toast, toast_until);
                        refresh_hud(
                            &mut overlay,
                            &HudScene {
                                mode: &mode,
                                frozen_frame: frozen_frame.as_ref(),
                                measurements: MeasurementView {
                                    held_rects: &held_rects,
                                    guides: &guides,
                                    stuck_measurements: &stuck_measurements,
                                },
                                pending_guide,
                                toast,
                                tolerance: current_tol_value(tol_level),
                                bias: edge_bias,
                                screen: ScreenSize {
                                    w: primary.bounds.w as i32,
                                    h: primary.bounds.h as i32,
                                },
                                flags: HudFlags {
                                    color_alternate,
                                    align_mode,
                                    alt_held,
                                    stuck_drag_committed: stuck_pill_drag_committed,
                                },
                                resize_handle: None,
                                context_menu: context_menu.as_ref(),
                            },
                            x,
                            y,
                        );
                    }
                } else if pressed_accel.is_some()
                    && pressed_accel == shortcut_accels.refresh_capture
                {
                    // Configured refresh-capture shortcut (default
                    // `R`) — recapture the screen so edge detection
                    // and the freeze-screen visual both see current
                    // content.
                    //
                    // On Wayland the overlay is part of the
                    // compositor's screencast, so capturing with it up
                    // would photograph our own frozen frame + HUD.
                    // Blink it transparent, let one clean compositor
                    // frame land, then capture. macOS captures below
                    // the overlay window and skips the blink.
                    #[cfg(target_os = "macos")]
                    let blink = false;
                    #[cfg(not(target_os = "macos"))]
                    let blink = effective_freeze_screen();
                    let was_visible = overlay.is_visible();
                    if blink {
                        overlay.hide();
                        std::thread::sleep(FREEZE_RECAPTURE_SETTLE);
                    }
                    match platform
                        .capture_screen_native_synchronous(primary.id)
                        .and_then(|frame| {
                            let background = if effective_freeze_screen() {
                                Some(frame.to_rgba_frame()?)
                            } else {
                                None
                            };
                            Ok((frame, background))
                        }) {
                        Ok((f, background)) => {
                            log::info!("frame refreshed");
                            frozen_frame = Some(f);
                            refresh_figma_correction_latch();
                            // Refresh the freeze-screen visual from
                            // the same clean (post-blink) capture.
                            overlay.set_background_frame(background);
                            // Re-show after the new background is
                            // queued, so the overlay never flashes the
                            // stale freeze frame.
                            if blink && was_visible {
                                overlay.show();
                            }
                            if let Some((x, y)) = last_pointer_xy {
                                last_hud_redraw = Instant::now();
                                let toast = current_toast(&active_toast, toast_until);
                                refresh_hud(
                                    &mut overlay,
                                    &HudScene {
                                        mode: &mode,
                                        frozen_frame: frozen_frame.as_ref(),
                                        measurements: MeasurementView {
                                            held_rects: &held_rects,
                                            guides: &guides,
                                            stuck_measurements: &stuck_measurements,
                                        },
                                        pending_guide,
                                        toast,
                                        tolerance: current_tol_value(tol_level),
                                        bias: edge_bias,
                                        screen: ScreenSize {
                                            w: primary.bounds.w as i32,
                                            h: primary.bounds.h as i32,
                                        },
                                        flags: HudFlags {
                                            color_alternate,
                                            align_mode,
                                            alt_held,
                                            stuck_drag_committed: stuck_pill_drag_committed,
                                        },
                                        resize_handle: None,
                                        context_menu: context_menu.as_ref(),
                                    },
                                    x,
                                    y,
                                );
                            }
                        }
                        Err(e) => {
                            // Capture failed — keep the old freeze
                            // frame, but still re-show the overlay so
                            // the blink doesn't leave it hidden.
                            if blink && was_visible {
                                overlay.show();
                            }
                            log::warn!("refresh capture failed: {e}");
                        }
                    }
                } else if pressed_accel.is_some()
                    && pressed_accel == shortcut_accels.take_normal_screenshot
                {
                    // Configured take-normal-screenshot shortcut
                    // (default `Ctrl+S`). Same teardown + detached
                    // spawn as the right-click menu's
                    // "Take Normal Screenshot" row.
                    do_take_normal_screenshot(
                        &mut MeasureSession {
                            mode: &mut mode,
                            overlay: &mut overlay,
                            platform: &platform,
                            monitor: primary.id,
                            frozen_frame: &mut frozen_frame,
                            capture_worker: &mut capture_worker,
                            prefs_hotkey: &mut prefs_hotkey,
                            prepared_activations: &mut prepared_activations,
                        },
                        &mut SessionContent {
                            held_rects: &mut held_rects,
                            guides: &mut guides,
                            stuck_measurements: &mut stuck_measurements,
                            nudge_selection: &mut nudge_selection,
                            last_selected_guide: &mut last_selected_guide,
                            pending_guide: &mut pending_guide,
                            pending_guide_shift_acked: &mut pending_guide_shift_acked,
                            active_toast: &mut active_toast,
                            toast_until: &mut toast_until,
                        },
                        color_alternate,
                        prefs_hotkey_accel,
                    );
                } else if pressed_accel.is_some() && pressed_accel == shortcut_accels.restore {
                    // Configured restore-session shortcut (default
                    // Shift+R). Restores held rects / guides /
                    // stuck measurements saved automatically on
                    // Esc-exit.
                    let toast_text = match load_session() {
                        Some((r, g, s)) => {
                            log::info!(
                                "session restored: {} rect(s), {} guide(s), {} stuck",
                                r.len(),
                                g.len(),
                                s.len(),
                            );
                            held_rects = r;
                            nudge_selection = None;
                            guides = g;
                            stuck_measurements = s;
                            "Session restored".to_string()
                        }
                        None => {
                            log::info!("no saved session to restore");
                            "No previous session".to_string()
                        }
                    };
                    active_toast = Some(HudToast { text: toast_text });
                    toast_until = Some(Instant::now() + Duration::from_millis(TOAST_TOLERANCE_MS));
                    spawn_toast_timer(
                        &combined_tx,
                        Duration::from_millis(TOAST_TOLERANCE_MS),
                        false,
                    );
                    if let Some((x, y)) = last_pointer_xy {
                        last_hud_redraw = Instant::now();
                        let toast = current_toast(&active_toast, toast_until);
                        refresh_hud(
                            &mut overlay,
                            &HudScene {
                                mode: &mode,
                                frozen_frame: frozen_frame.as_ref(),
                                measurements: MeasurementView {
                                    held_rects: &held_rects,
                                    guides: &guides,
                                    stuck_measurements: &stuck_measurements,
                                },
                                pending_guide,
                                toast,
                                tolerance: current_tol_value(tol_level),
                                bias: edge_bias,
                                screen: ScreenSize {
                                    w: primary.bounds.w as i32,
                                    h: primary.bounds.h as i32,
                                },
                                flags: HudFlags {
                                    color_alternate,
                                    align_mode,
                                    alt_held,
                                    stuck_drag_committed: stuck_pill_drag_committed,
                                },
                                resize_handle: None,
                                context_menu: context_menu.as_ref(),
                            },
                            x,
                            y,
                        );
                    }
                } else if pressed_accel.is_some() && pressed_accel == shortcut_accels.capture {
                    // Configured capture shortcut (default Enter) —
                    // copy the dimensions of the hovered held rect
                    // (or the only rect if just one exists) using
                    // the configured CopyFormat.
                    let cursor_px = last_pointer_xy.map(|(x, y)| Px::new(x as i32, y as i32));
                    let target = cursor_px
                        .and_then(|c| {
                            held_rects.iter().find(|r| {
                                let rs = Px::new(r.rect_start.0 as i32, r.rect_start.1 as i32);
                                let re = Px::new(r.rect_end.0 as i32, r.rect_end.1 as i32);
                                cursor_in_held_rect(c, rs, re) || cursor_over_pill(c, rs, re)
                            })
                        })
                        .or_else(|| (held_rects.len() == 1).then(|| &held_rects[0]));
                    if let Some(rect) = target {
                        let w = (rect.rect_end.0 - rect.rect_start.0).abs().round() as u32;
                        let h = (rect.rect_end.1 - rect.rect_start.1).abs().round() as u32;
                        let g = current_settings().general;
                        let text = g.copy_dimensions_format.render(
                            w,
                            h,
                            g.copy_dimensions_unit,
                            g.copy_dimensions_rem_base,
                            g.copy_dimensions_linebreak,
                        );
                        if let Err(e) = write_clipboard_text(&text) {
                            log::warn!("copy dimensions: {e:#}");
                        } else {
                            log::info!("copied dimensions: {text:?}");
                            active_toast = Some(HudToast {
                                text: if g.copy_dimensions_linebreak {
                                    format!("Copied to clipboard:\n\n{text}")
                                } else {
                                    format!("Copied to clipboard: {text}")
                                },
                            });
                            toast_until =
                                Some(Instant::now() + Duration::from_millis(TOAST_COPY_MS));
                            spawn_toast_timer(
                                &combined_tx,
                                Duration::from_millis(TOAST_COPY_MS),
                                false,
                            );
                            if let Some((x, y)) = last_pointer_xy {
                                last_hud_redraw = Instant::now();
                                let toast = current_toast(&active_toast, toast_until);
                                refresh_hud(
                                    &mut overlay,
                                    &HudScene {
                                        mode: &mode,
                                        frozen_frame: frozen_frame.as_ref(),
                                        measurements: MeasurementView {
                                            held_rects: &held_rects,
                                            guides: &guides,
                                            stuck_measurements: &stuck_measurements,
                                        },
                                        pending_guide,
                                        toast,
                                        tolerance: current_tol_value(tol_level),
                                        bias: edge_bias,
                                        screen: ScreenSize {
                                            w: primary.bounds.w as i32,
                                            h: primary.bounds.h as i32,
                                        },
                                        flags: HudFlags {
                                            color_alternate,
                                            align_mode,
                                            alt_held,
                                            stuck_drag_committed: stuck_pill_drag_committed,
                                        },
                                        resize_handle: None,
                                        context_menu: context_menu.as_ref(),
                                    },
                                    x,
                                    y,
                                );
                            }
                        }
                    } else {
                        log::info!("Enter: no held rect under cursor — nothing to copy");
                    }
                } else if matches_nudge(&pressed_accel, &shortcut_accels).is_some() {
                    // Configured nudge shortcuts (default arrow
                    // keys). SHIFT is treated as a 10× step
                    // multiplier independent of the bound key, so a
                    // user who binds e.g. SHIFT+H+W would still get
                    // the multiplier on top.
                    let dir = matches_nudge(&pressed_accel, &shortcut_accels)
                        .expect("matches_nudge guarded above");
                    // If a selection is already pinned (cursor
                    // hasn't moved ≥ NUDGE_RELEASE_PX since pin
                    // time), keep operating on it. Otherwise try
                    // to grab a fresh rect under the cursor.
                    let idx = nudge_selection
                        .filter(|s| s.rect_idx < held_rects.len())
                        .map(|s| s.rect_idx)
                        .or_else(|| {
                            last_pointer_xy.and_then(|(x, y)| {
                                let c = Px::new(x as i32, y as i32);
                                held_rects.iter().position(|r| {
                                    let rs = Px::new(r.rect_start.0 as i32, r.rect_start.1 as i32);
                                    let re = Px::new(r.rect_end.0 as i32, r.rect_end.1 as i32);
                                    cursor_in_held_rect(c, rs, re) || cursor_over_pill(c, rs, re)
                                })
                            })
                        });
                    // Fallback: when no held rect is the target, nudge
                    // the last-selected guide instead (the one the user
                    // just placed or just dragged). Each press = 1px
                    // (10px with SHIFT). Perpendicular arrows are no-ops
                    // — a horizontal guide only moves Up/Down, a
                    // vertical guide only moves Left/Right.
                    if idx.is_none() {
                        if let Some(g_idx) = last_selected_guide.filter(|i| *i < guides.len()) {
                            let step: i32 = if shift_held { 10 } else { 1 };
                            let nudged = apply_guide_nudge(&mut guides, g_idx, dir, step);
                            if nudged {
                                nudge_guide_idx = Some(g_idx);
                                nudge_selection = None;
                                log::debug!(
                                    "guide nudge {:?} by {} px → {}",
                                    dir,
                                    step,
                                    guides[g_idx].position
                                );
                                if let Some((px_x, px_y)) = last_pointer_xy {
                                    last_hud_redraw = Instant::now();
                                    let toast = current_toast(&active_toast, toast_until);
                                    refresh_hud(
                                        &mut overlay,
                                        &HudScene {
                                            mode: &mode,
                                            frozen_frame: frozen_frame.as_ref(),
                                            measurements: MeasurementView {
                                                held_rects: &held_rects,
                                                guides: &guides,
                                                stuck_measurements: &stuck_measurements,
                                            },
                                            pending_guide,
                                            toast,
                                            tolerance: current_tol_value(tol_level),
                                            bias: edge_bias,
                                            screen: ScreenSize {
                                                w: primary.bounds.w as i32,
                                                h: primary.bounds.h as i32,
                                            },
                                            flags: HudFlags {
                                                color_alternate,
                                                align_mode,
                                                alt_held,
                                                stuck_drag_committed: stuck_pill_drag_committed,
                                            },
                                            resize_handle: None,
                                            context_menu: context_menu.as_ref(),
                                        },
                                        px_x,
                                        px_y,
                                    );
                                }
                                // Spawn (or restart) the repeat timer
                                // so holding the arrow key continues to
                                // nudge — same pattern as held-rect
                                // nudges, just routed via
                                // `nudge_guide_idx` in the tick handler.
                                if !is_repeat {
                                    nudge_generation = nudge_generation.wrapping_add(1);
                                    let this_gen = nudge_generation;
                                    nudge_active_gen
                                        .store(this_gen, std::sync::atomic::Ordering::Relaxed);
                                    active_nudge = Some((dir, this_gen, keysym));
                                    let tx = combined_tx.clone();
                                    let atomic = nudge_active_gen.clone();
                                    std::thread::Builder::new()
                                        .name("vernier-nudge-repeat".into())
                                        .spawn(move || {
                                            std::thread::sleep(Duration::from_millis(
                                                NUDGE_INITIAL_DELAY_MS,
                                            ));
                                            loop {
                                                if atomic.load(std::sync::atomic::Ordering::Relaxed)
                                                    != this_gen
                                                {
                                                    return;
                                                }
                                                if tx
                                                    .send(MainEvent::NudgeTick {
                                                        dir,
                                                        generation: this_gen,
                                                    })
                                                    .is_err()
                                                {
                                                    return;
                                                }
                                                std::thread::sleep(Duration::from_millis(
                                                    NUDGE_INTERVAL_MS,
                                                ));
                                            }
                                        })
                                        .ok();
                                }
                            }
                            continue;
                        }
                        continue;
                    }
                    let idx = idx.expect("guarded by is_none check");
                    // Switching to a held-rect nudge — clear any
                    // lingering guide-nudge target so the tick handler
                    // doesn't keep moving an unrelated guide.
                    nudge_guide_idx = None;
                    // Pin / refresh the selection on every fresh
                    // press so the anchor tracks the most recent
                    // mouse position the user committed to.
                    if let Some((x, y)) = last_pointer_xy {
                        nudge_selection = Some(NudgeSelection {
                            rect_idx: idx,
                            anchor: (x, y),
                        });
                    }
                    apply_nudge_step(
                        NudgeStep {
                            dir,
                            idx,
                            shift_held,
                        },
                        &mut held_rects,
                        &mut overlay,
                        &mut last_hud_redraw,
                        &NudgeRenderCtx {
                            mode: &mode,
                            frozen_frame: frozen_frame.as_ref(),
                            guides: &guides,
                            stuck_measurements: &stuck_measurements,
                            pending_guide,
                            last_pointer_xy,
                            active_toast: &active_toast,
                            toast_until,
                            tolerance: current_tol_value(tol_level),
                            bias: edge_bias,
                            screen: ScreenSize {
                                w: primary.bounds.w as i32,
                                h: primary.bounds.h as i32,
                            },
                            flags: HudFlags {
                                color_alternate,
                                align_mode,
                                alt_held,
                                stuck_drag_committed: stuck_pill_drag_committed,
                            },
                            context_menu: context_menu.as_ref(),
                        },
                    );
                    // Start (or restart) the auto-repeat timer for
                    // this direction. Bumping the generation
                    // invalidates any previously-spawned thread.
                    if !is_repeat {
                        nudge_generation = nudge_generation.wrapping_add(1);
                        let this_gen = nudge_generation;
                        nudge_active_gen.store(this_gen, std::sync::atomic::Ordering::Relaxed);
                        active_nudge = Some((dir, this_gen, keysym));
                        let tx = combined_tx.clone();
                        let atomic = nudge_active_gen.clone();
                        std::thread::Builder::new()
                            .name("vernier-nudge-repeat".into())
                            .spawn(move || {
                                std::thread::sleep(Duration::from_millis(NUDGE_INITIAL_DELAY_MS));
                                loop {
                                    if atomic.load(std::sync::atomic::Ordering::Relaxed) != this_gen
                                    {
                                        return;
                                    }
                                    if tx
                                        .send(MainEvent::NudgeTick {
                                            dir,
                                            generation: this_gen,
                                        })
                                        .is_err()
                                    {
                                        return;
                                    }
                                    std::thread::sleep(Duration::from_millis(NUDGE_INTERVAL_MS));
                                }
                            })
                            .ok();
                    }
                }
            }
            MainEvent::Platform(other) => log::debug!("platform event: {other:?}"),
            MainEvent::Ipc(
                control_cmd @ (IpcCmd::Toggle | IpcCmd::Activate | IpcCmd::Deactivate),
            ) => {
                let control = match control_cmd {
                    IpcCmd::Toggle => MeasurementControl::Toggle,
                    IpcCmd::Activate => MeasurementControl::Activate,
                    IpcCmd::Deactivate => MeasurementControl::Deactivate,
                    _ => unreachable!(),
                };
                if should_transition_measurement(&mode, control) {
                    prepared_activations.invalidate();
                    // Explicit shell controls always enter or leave a
                    // clean top-level mode. An idempotent no-op leaves
                    // an in-progress interaction untouched.
                    pending_guide = None;
                    pending_guide_shift_acked = false;
                    follow_pointer!();
                    toggle_measurement(
                        &mut MeasureSession {
                            mode: &mut mode,
                            overlay: &mut overlay,
                            platform: &platform,
                            monitor: primary.id,
                            frozen_frame: &mut frozen_frame,
                            capture_worker: &mut capture_worker,
                            prefs_hotkey: &mut prefs_hotkey,
                            prepared_activations: &mut prepared_activations,
                        },
                        MeasurementView {
                            held_rects: &held_rects,
                            guides: &guides,
                            stuck_measurements: &stuck_measurements,
                        },
                        color_alternate,
                        prefs_hotkey_accel,
                    );
                }
            }
            MainEvent::Ipc(IpcCmd::CompanionPrepareActivate { reply }) => {
                prepared_activations.invalidate();
                let response = if !matches!(mode, InteractionMode::Idle) {
                    "error: measurement mode is already active\n".to_owned()
                } else {
                    // The frame pinned here is the one the measurement will
                    // use, so choose the screen now. Activation keeps it.
                    follow_pointer!();
                    let has_persisted_content = !held_rects.is_empty()
                        || !guides.is_empty()
                        || !stuck_measurements.is_empty();
                    let restore_overlay = prepared_capture_needs_overlay_hide(
                        &mode,
                        has_persisted_content,
                        overlay.is_visible(),
                    );
                    if restore_overlay {
                        // The persisted idle HUD is click-through but still
                        // compositor-visible. Hide it before the backend's
                        // settle interval so grim cannot pin Vernier's own
                        // guides or measurements into the clean frame.
                        overlay.hide();
                    }
                    let capture = platform.capture_screen_native_synchronous(primary.id);
                    if restore_overlay {
                        // Preparation does not change background-mode state;
                        // restore the passthrough HUD on success and error.
                        overlay.show();
                    }
                    match capture {
                        Ok(frame) => {
                            let token =
                                prepared_activations.prepare(frame, primary.id, Instant::now());
                            spawn_prepared_activation_expiry(&combined_tx, token.clone());
                            log::info!("shell companion prepared popup-free measurement frame");
                            prepared_activation_json(&token).unwrap_or_else(|error| {
                                prepared_activations.invalidate();
                                format!("error: serialize prepared activation: {error}\n")
                            })
                        }
                        Err(error) => {
                            format!("error: prepare popup-free measurement capture: {error}\n")
                        }
                    }
                };
                let _ = reply.send(response);
            }
            MainEvent::Ipc(IpcCmd::CompanionActivate { token, reply }) => {
                let response = if !matches!(mode, InteractionMode::Idle) {
                    // A valid token is one-shot even if an external control
                    // won the race and activated measurement first. A bogus
                    // token must not disturb the actual owner's preparation.
                    prepared_activations.cancel(&token);
                    "error: measurement mode is already active\n".to_owned()
                } else {
                    match prepared_activations.consume(&token, primary.id, Instant::now()) {
                        Ok(frame) => {
                            pending_guide = None;
                            pending_guide_shift_acked = false;
                            let activated = toggle_measurement_with_frame(
                                &mut MeasureSession {
                                    mode: &mut mode,
                                    overlay: &mut overlay,
                                    platform: &platform,
                                    monitor: primary.id,
                                    frozen_frame: &mut frozen_frame,
                                    capture_worker: &mut capture_worker,
                                    prefs_hotkey: &mut prefs_hotkey,
                                    prepared_activations: &mut prepared_activations,
                                },
                                MeasurementView {
                                    held_rects: &held_rects,
                                    guides: &guides,
                                    stuck_measurements: &stuck_measurements,
                                },
                                color_alternate,
                                prefs_hotkey_accel,
                                Some(frame),
                            );
                            if activated {
                                log::info!(
                                    "shell companion activated its prepared measurement frame"
                                );
                                "ok\n".to_owned()
                            } else {
                                "error: prepared measurement activation failed\n".to_owned()
                            }
                        }
                        Err(error) => format!("error: {error}\n"),
                    }
                };
                let _ = reply.send(response);
            }
            MainEvent::Ipc(IpcCmd::CompanionCancelActivate { token, reply }) => {
                prepared_activations.cancel(&token);
                let _ = reply.send("ok\n".to_owned());
            }
            MainEvent::Ipc(IpcCmd::Clear { reply }) => {
                log::info!(
                    "ipc: clear {} rect(s), {} guide(s), {} pinned",
                    held_rects.len(),
                    guides.len(),
                    stuck_measurements.len(),
                );

                // Clear persisted measurements and every transient selector
                // that could still reference one of their old indexes. This
                // makes the external command safe even if it arrives during a
                // draw, resize, guide drag, nudge repeat, or open HUD menu.
                held_rects.clear();
                guides.clear();
                stuck_measurements.clear();
                pending_guide = None;
                pending_guide_shift_acked = false;
                drawing_start_guide_snap = GuidePointSnap::default();
                nudge_selection = None;
                nudge_guide_idx = None;
                last_selected_guide = None;
                nudge_generation = nudge_generation.wrapping_add(1);
                nudge_active_gen.store(nudge_generation, std::sync::atomic::Ordering::Relaxed);
                active_nudge = None;
                dragging_guide = None;
                guide_press_pos = None;
                last_guide_click = None;
                dragging_stuck_pill = None;
                stuck_press_pos = None;
                stuck_initial_offset = (0.0, 0.0);
                stuck_pill_drag_committed = false;
                resizing = None;
                context_menu = None;
                active_toast = None;
                toast_until = None;

                if matches!(mode, InteractionMode::Idle) {
                    // Clearing the last background-mode drawing must make the
                    // passthrough overlay disappear immediately.
                    overlay.set_background_frame(None);
                    overlay.set_input_capturing(false);
                    overlay.set_hud(None);
                    overlay.hide();
                } else {
                    // Match the in-overlay Clear All action: keep measuring,
                    // but normalize any partial interaction back to Hover and
                    // repaint an empty HUD at the current cursor.
                    let (x, y) = last_pointer_xy.unwrap_or((-100.0, -100.0));
                    mode = InteractionMode::Hover {
                        cursor: Px::new(x.round() as i32, y.round() as i32),
                    };
                    last_hud_redraw = Instant::now();
                    refresh_hud(
                        &mut overlay,
                        &HudScene {
                            mode: &mode,
                            frozen_frame: frozen_frame.as_ref(),
                            measurements: MeasurementView {
                                held_rects: &held_rects,
                                guides: &guides,
                                stuck_measurements: &stuck_measurements,
                            },
                            pending_guide,
                            toast: None,
                            tolerance: current_tol_value(tol_level),
                            bias: edge_bias,
                            screen: ScreenSize {
                                w: primary.bounds.w as i32,
                                h: primary.bounds.h as i32,
                            },
                            flags: HudFlags {
                                color_alternate,
                                align_mode,
                                alt_held,
                                stuck_drag_committed: false,
                            },
                            resize_handle: None,
                            context_menu: None,
                        },
                        x,
                        y,
                    );
                }
                if system_pointer_visible {
                    overlay.set_system_pointer_visible(false);
                    system_pointer_visible = false;
                }
                if pointing_hand_cursor {
                    overlay.set_pointing_hand_cursor(false);
                    pointing_hand_cursor = false;
                }
                let _ = reply.send("ok\n".to_owned());
            }
            MainEvent::Ipc(IpcCmd::Status { reply }) => {
                let current_shortcuts = current_settings().shortcuts;
                let status = DaemonStatus::snapshot(
                    &mode,
                    held_rects.len(),
                    guides.len(),
                    stuck_measurements.len(),
                    companion_lease.attached,
                    &current_shortcuts,
                );
                let response = status
                    .to_json_line()
                    .unwrap_or_else(|e| format!("error: serialize status: {e}\n"));
                let _ = reply.send(response);
            }
            MainEvent::Ipc(IpcCmd::CompanionAttach { reply }) => {
                let was_attached = companion_lease.attached;
                let generation = companion_lease.attach();
                if !was_attached {
                    if let Some(handle) = tray.as_mut() {
                        handle.set_active(false);
                    }
                    log::info!("shell companion attached; generic tray item is passive");
                }
                spawn_companion_lease_expiry(&combined_tx, generation);
                let _ = reply.send(());
            }
            MainEvent::Ipc(IpcCmd::Quit) => {
                log::info!("ipc: quit");
                break;
            }
            MainEvent::Ipc(IpcCmd::Capture(path)) => {
                log::info!("ipc: capture → {}", path.display());
                match platform.capture_screen(primary.id) {
                    Ok(frame) => match save_frame_png(&path, &frame) {
                        Ok(_) => log::info!(
                            "capture saved: {} ({}x{})",
                            path.display(),
                            frame.width,
                            frame.height
                        ),
                        Err(e) => log::error!("save_frame_png: {e:#}"),
                    },
                    Err(e) => log::error!("capture_screen: {e}"),
                }
            }
            MainEvent::Ipc(IpcCmd::DetectEdges {
                x,
                y,
                tolerance,
                bias,
                reply,
            }) => {
                let effective_bias = bias.unwrap_or(edge_bias);
                log::info!("ipc: detect-edges ({x},{y}) tol={tolerance} bias={effective_bias:?}");
                let resp = match platform.capture_screen(primary.id) {
                    Ok(frame) => format_edges(&frame, x, y, tolerance, effective_bias),
                    Err(e) => format!("error: capture_screen: {e}\n"),
                };
                let _ = reply.send(resp);
            }
            MainEvent::Ipc(IpcCmd::ReloadSettings) => {
                log::info!("ipc: reload-settings");
                match Settings::load() {
                    Ok(s) => {
                        if let Err(e) = apply_autostart(&s.general) {
                            log::warn!("autostart: {e:#}");
                        }
                        // Reset live tolerance to the new default so the
                        // user immediately sees their pref reflected.
                        tol_level = s.tolerance.default_level;
                        edge_bias = s.edge_bias.default;
                        shortcut_accels = parse_shortcut_accels(&s);
                        align_mode = shortcut_accels
                            .crosshair
                            .map(|m| modifier_held(m, shift_held, ctrl_held, alt_held, super_held))
                            .unwrap_or(false);
                        log_shortcut_accels(&shortcut_accels);
                        // Re-register the toggle hotkey if the user
                        // changed it. An empty / unparseable
                        // setting unregisters without re-binding.
                        let new_accel_opt = if s.shortcuts.toggle.trim().is_empty() {
                            None
                        } else {
                            Accelerator::parse(&s.shortcuts.toggle)
                        };
                        if new_accel_opt != current_accel {
                            // Tear down the previous bind no matter
                            // what the new one is.
                            if let Some(old) = current_accel {
                                if on_hyprland {
                                    let _ = unregister_hyprland_toggle(&old);
                                } else if let Some(prev) = current_hotkey.take() {
                                    if let Err(e) = platform.unregister_hotkey(prev) {
                                        log::warn!("unregister old hotkey: {e:#}");
                                    }
                                }
                            }
                            // Register the new bind only if there is one.
                            if let Some(accel) = new_accel_opt {
                                if on_hyprland {
                                    if register_hyprland_toggle(&accel) {
                                        log::info!(
                                            "toggle hotkey changed to {}",
                                            accel.to_string_key(),
                                        );
                                    } else {
                                        log::warn!(
                                            "hyprctl bind for new toggle {} failed",
                                            accel.to_string_key(),
                                        );
                                    }
                                } else {
                                    match platform.register_hotkey(accel, "Toggle Vernier") {
                                        Ok(id) => {
                                            log::info!(
                                                "toggle hotkey changed to {}",
                                                accel.to_string_key(),
                                            );
                                            current_hotkey = Some(id);
                                        }
                                        Err(e) => log::warn!(
                                            "register new hotkey {}: {e:#}",
                                            accel.to_string_key(),
                                        ),
                                    }
                                }
                            } else {
                                log::info!("toggle hotkey cleared (no shortcut configured)");
                            }
                            current_accel = new_accel_opt;
                        }
                        // The bridge manager applies this idempotently:
                        // disabling closes the listener, and changing
                        // the configured port invalidates old clients
                        // before rebinding.
                        if s.integrations.figma_zoom_correction {
                            #[cfg(target_os = "macos")]
                            spawn_focused_app_watcher(Arc::clone(&platform));
                            if on_hyprland {
                                spawn_active_window_watcher();
                            }
                        }
                        vernier_platform::figma_bridge::configure(
                            s.integrations
                                .figma_zoom_correction
                                .then_some(s.integrations.figma_bridge_port),
                        );
                        let was_frozen = effective_freeze_screen();
                        replace_settings(s);
                        let is_frozen = effective_freeze_screen();
                        // freeze_screen toggled mid-session while
                        // measure mode is on: spin the capture worker
                        // up or down to match. Freeze → live needs a
                        // fresh capture worker; live → freeze must
                        // stop the existing worker so it isn't still
                        // pegging CPU producing frames nobody reads.
                        if was_frozen != is_frozen && !matches!(mode, InteractionMode::Idle) {
                            if is_frozen {
                                if let Some(w) = capture_worker.take() {
                                    w.stop();
                                }
                            } else {
                                capture_worker = Some(CaptureWorker::start(
                                    Arc::clone(&platform),
                                    primary.id,
                                    LIVE_CAPTURE_INTERVAL,
                                ));
                            }
                        }
                        // Push a fresh HUD frame so prefs that
                        // affect overlay rendering (show_cursor,
                        // display_units, wh_indicators, guide
                        // color, etc.) take effect immediately
                        // rather than on the next pointer move.
                        // Also re-run refresh_frame_if_live so
                        // toggling freeze_screen ↔ live picks up
                        // a current frame on save instead of
                        // waiting for the next pointer event.
                        if !matches!(mode, InteractionMode::Idle) {
                            refresh_frame_if_live(capture_worker.as_ref(), &mut frozen_frame);
                            if let Some((x, y)) = last_pointer_xy {
                                last_hud_redraw = Instant::now();
                                let toast = current_toast(&active_toast, toast_until);
                                refresh_hud(
                                    &mut overlay,
                                    &HudScene {
                                        mode: &mode,
                                        frozen_frame: frozen_frame.as_ref(),
                                        measurements: MeasurementView {
                                            held_rects: &held_rects,
                                            guides: &guides,
                                            stuck_measurements: &stuck_measurements,
                                        },
                                        pending_guide,
                                        toast,
                                        tolerance: current_tol_value(tol_level),
                                        bias: edge_bias,
                                        screen: ScreenSize {
                                            w: primary.bounds.w as i32,
                                            h: primary.bounds.h as i32,
                                        },
                                        flags: HudFlags {
                                            color_alternate,
                                            align_mode,
                                            alt_held,
                                            stuck_drag_committed: stuck_pill_drag_committed,
                                        },
                                        resize_handle: None,
                                        context_menu: context_menu.as_ref(),
                                    },
                                    x,
                                    y,
                                );
                            }
                        }
                    }
                    Err(e) => log::warn!("reload settings: {e:#}"),
                }
            }
            MainEvent::Ipc(IpcCmd::OpenPrefs) => {
                ensure_prefs_window(&mut prefs_child);
            }
            MainEvent::ToastElapsed { exit_measurement } => {
                // A timer thread fires when its toast duration elapses.
                // If a fresher toast is still active (user hit +/-
                // again, or the screenshot toast superseded a tolerance
                // toast), keep waiting — the newer timer's elapsed
                // event will handle the dismissal.
                let now = Instant::now();
                let still_active = toast_until.is_some_and(|t| now < t);
                if still_active {
                    continue;
                }
                active_toast = None;
                toast_until = None;
                if exit_measurement {
                    toggle_measurement(
                        &mut MeasureSession {
                            mode: &mut mode,
                            overlay: &mut overlay,
                            platform: &platform,
                            monitor: primary.id,
                            frozen_frame: &mut frozen_frame,
                            capture_worker: &mut capture_worker,
                            prefs_hotkey: &mut prefs_hotkey,
                            prepared_activations: &mut prepared_activations,
                        },
                        MeasurementView {
                            held_rects: &held_rects,
                            guides: &guides,
                            stuck_measurements: &stuck_measurements,
                        },
                        color_alternate,
                        prefs_hotkey_accel,
                    );
                } else if let Some((x, y)) = last_pointer_xy {
                    last_hud_redraw = Instant::now();
                    refresh_hud(
                        &mut overlay,
                        &HudScene {
                            mode: &mode,
                            frozen_frame: frozen_frame.as_ref(),
                            measurements: MeasurementView {
                                held_rects: &held_rects,
                                guides: &guides,
                                stuck_measurements: &stuck_measurements,
                            },
                            pending_guide,
                            toast: None,
                            tolerance: current_tol_value(tol_level),
                            bias: edge_bias,
                            screen: ScreenSize {
                                w: primary.bounds.w as i32,
                                h: primary.bounds.h as i32,
                            },
                            flags: HudFlags {
                                color_alternate,
                                align_mode,
                                alt_held,
                                stuck_drag_committed: stuck_pill_drag_committed,
                            },
                            resize_handle: None,
                            context_menu: context_menu.as_ref(),
                        },
                        x,
                        y,
                    );
                }
            }
            MainEvent::NudgeTick { dir, generation } => {
                // Stale ticks (a newer key was pressed or the user
                // released the held key) bump the active generation
                // so we ignore them here.
                if active_nudge.map(|(_, g, _)| g) != Some(generation) {
                    continue;
                }
                if matches!(mode, InteractionMode::Idle) {
                    continue;
                }
                // Guide repeat takes precedence: if the initial press
                // nudged a guide, every subsequent tick should keep
                // nudging that same guide until the key releases.
                if let Some(g_idx) = nudge_guide_idx.filter(|i| *i < guides.len()) {
                    let step: i32 = if shift_held { 10 } else { 1 };
                    if apply_guide_nudge(&mut guides, g_idx, dir, step) {
                        if let Some((px_x, px_y)) = last_pointer_xy {
                            last_hud_redraw = Instant::now();
                            let toast = current_toast(&active_toast, toast_until);
                            refresh_hud(
                                &mut overlay,
                                &HudScene {
                                    mode: &mode,
                                    frozen_frame: frozen_frame.as_ref(),
                                    measurements: MeasurementView {
                                        held_rects: &held_rects,
                                        guides: &guides,
                                        stuck_measurements: &stuck_measurements,
                                    },
                                    pending_guide,
                                    toast,
                                    tolerance: current_tol_value(tol_level),
                                    bias: edge_bias,
                                    screen: ScreenSize {
                                        w: primary.bounds.w as i32,
                                        h: primary.bounds.h as i32,
                                    },
                                    flags: HudFlags {
                                        color_alternate,
                                        align_mode,
                                        alt_held,
                                        stuck_drag_committed: stuck_pill_drag_committed,
                                    },
                                    resize_handle: None,
                                    context_menu: context_menu.as_ref(),
                                },
                                px_x,
                                px_y,
                            );
                        }
                    }
                    continue;
                }
                let Some(sel) = nudge_selection else { continue };
                if sel.rect_idx >= held_rects.len() {
                    nudge_selection = None;
                    continue;
                }
                apply_nudge_step(
                    NudgeStep {
                        dir,
                        idx: sel.rect_idx,
                        shift_held,
                    },
                    &mut held_rects,
                    &mut overlay,
                    &mut last_hud_redraw,
                    &NudgeRenderCtx {
                        mode: &mode,
                        frozen_frame: frozen_frame.as_ref(),
                        guides: &guides,
                        stuck_measurements: &stuck_measurements,
                        pending_guide,
                        last_pointer_xy,
                        active_toast: &active_toast,
                        toast_until,
                        tolerance: current_tol_value(tol_level),
                        bias: edge_bias,
                        screen: ScreenSize {
                            w: primary.bounds.w as i32,
                            h: primary.bounds.h as i32,
                        },
                        flags: HudFlags {
                            color_alternate,
                            align_mode,
                            alt_held,
                            stuck_drag_committed: stuck_pill_drag_committed,
                        },
                        context_menu: context_menu.as_ref(),
                    },
                );
            }
            MainEvent::PollDisplays => {
                // Apply a rebuild deferred from a change detected
                // mid-measurement, now that we're back at Idle.
                if pending_overlay_rebuild && matches!(mode, InteractionMode::Idle) {
                    match platform.create_overlay(primary.id) {
                        Ok(o) => {
                            replace_overlay(
                                &mut overlay,
                                o,
                                OverlayPointerMemory {
                                    system_pointer_visible: &mut system_pointer_visible,
                                    pointing_hand_cursor: &mut pointing_hand_cursor,
                                },
                            );
                            pending_overlay_rebuild = false;
                            log::info!("display change: overlay rebuilt post-measurement");
                        }
                        Err(e) => log::warn!("deferred overlay rebuild failed: {e:#}"),
                    }
                }
                // Re-query monitors; react to a geometry / scale change.
                let fresh = match platform.monitors() {
                    Ok(m) => m,
                    Err(e) => {
                        log::debug!("display poll: monitors() failed: {e:#}");
                        continue;
                    }
                };
                let new_primary = tracked_monitor(&fresh, primary.id);
                let primary_changed = primary_monitor_changed(&primary, new_primary.as_ref());
                if primary_changed {
                    // A pinned frame's output name, coordinate space, or pixel
                    // scale no longer matches the compositor snapshot it came
                    // from. Invalidate before rebuilding or deferring overlay
                    // state so no later activation can consume stale pixels.
                    prepared_activations.invalidate();
                }
                if let Some(np) = new_primary {
                    if primary_changed {
                        log::info!(
                            "display changed: {:?} {} {}x{} scale={} primary={} -> {:?} {} {}x{} scale={} primary={}",
                            primary.id,
                            primary.name,
                            primary.bounds.w,
                            primary.bounds.h,
                            primary.scale_factor,
                            primary.is_primary,
                            np.id,
                            np.name,
                            np.bounds.w,
                            np.bounds.h,
                            np.scale_factor,
                            np.is_primary,
                        );
                        primary = np;
                        set_primary_scale_factor(primary.scale_factor);
                        if matches!(mode, InteractionMode::Idle) {
                            // Idle: rebuild now — the new surface picks
                            // up the fresh buffer scale immediately.
                            match platform.create_overlay(primary.id) {
                                Ok(o) => replace_overlay(
                                    &mut overlay,
                                    o,
                                    OverlayPointerMemory {
                                        system_pointer_visible: &mut system_pointer_visible,
                                        pointing_hand_cursor: &mut pointing_hand_cursor,
                                    },
                                ),
                                Err(e) => log::warn!("overlay rebuild failed: {e:#}"),
                            }
                        } else {
                            // Mid-measurement: coordinate math already
                            // tracks the new `primary`; defer the
                            // overlay surface rebuild to the next Idle.
                            pending_overlay_rebuild = true;
                        }
                    }
                }
            }
            MainEvent::CompanionLeaseElapsed { generation } => {
                if companion_lease.expire(generation) {
                    prepared_activations.invalidate();
                    if let Some(handle) = tray.as_mut() {
                        handle.set_active(true);
                    }
                    log::info!("shell companion lease expired; generic tray item is active");
                }
            }
            MainEvent::PreparedActivationElapsed { token } => {
                if prepared_activations.expire(&token, Instant::now()) {
                    log::debug!("expired unused shell companion activation frame");
                }
            }
        }
    }

    // Remove the tray while the platform event loop is still alive. On macOS
    // this synchronously unregisters the NSStatusItem before NSApp is stopped,
    // preventing a dead menu-bar item from surviving the Quit action.
    drop(tray.take());

    // Clean up the runtime hyprctl bind so the next daemon launch
    // doesn't stack duplicates (and so a stale `vernier toggle`
    // bind doesn't keep firing into a dead IPC socket).
    if on_hyprland {
        if let Some(accel) = current_accel {
            let _ = unregister_hyprland_toggle(&accel);
        }
    }
    vernier_platform::figma_bridge::stop();
    let _ = std::fs::remove_file(&socket_path);
    Ok(())
}

/// Foreground color for HUD strokes and pills. Coral red by default;
/// black when the user has toggled the alternate palette with `x`.
/// Process-wide settings cache. The daemon initialises it on
/// startup, the IPC `reload-settings` handler swaps in a fresh load
/// after the prefs UI saves, and rendering helpers read through it
/// to avoid threading `&Settings` through every call site.
fn settings_lock() -> &'static std::sync::Mutex<Settings> {
    use std::sync::{Mutex, OnceLock};
    static CELL: OnceLock<Mutex<Settings>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(Settings::load().unwrap_or_default()))
}

fn current_tol_value(level: vernier_core::ToleranceLevel) -> u32 {
    current_settings().tolerance.value_for(level)
}

fn current_settings() -> Settings {
    settings_lock().lock().unwrap().clone()
}

fn replace_settings(s: Settings) {
    *settings_lock().lock().unwrap() = s;
}

/// The freeze-screen mode the daemon actually runs with — the only
/// place the rest of the daemon should consult when deciding between
/// the frozen-snapshot path and the live-capture path.
///
/// On Linux this is forced ON regardless of `general.freeze_screen`.
/// Live (non-frozen) mode on Wayland depends on the compositor
/// keeping Vernier's own overlay out of the screencast it feeds back
/// to edge detection, and no compositor exposes a layer-exclusion
/// mechanism for that yet — so live mode there ends up measuring our
/// own crosshair. The prefs UI locks the toggle on for Linux too,
/// but this gate is the real enforcement (a hand-edited TOML can't
/// get around it). Re-enable by flipping the Linux branch to return
/// the real setting once compositor layer-exclusion support lands.
///
/// On macOS the setting is honoured: `CGWindowListCreateImage`
/// captures below the overlay window, so live mode sees clean
/// frames.
fn effective_freeze_screen() -> bool {
    if cfg!(target_os = "linux") {
        true
    } else {
        current_settings().general.freeze_screen
    }
}

fn hud_foreground(alt: bool) -> vernier_platform::Color {
    use vernier_platform::Color;
    let s = current_settings();
    let c = if alt {
        s.appearance.alternative_color
    } else {
        s.appearance.primary_color
    };
    Color::rgba(c.r, c.g, c.b, c.a)
}

/// Build the [`HudMeasurementFormat`] that matches whatever the
/// renderer will pick up from `current_settings()`. Used by the
/// hit-test path so pill placement comes out the same as on screen.
fn current_measurement_format() -> HudMeasurementFormat {
    let s = current_settings();
    let unit_suffix = if s.general.display_units {
        "px".to_string()
    } else {
        String::new()
    };
    let (dimension_divisor, figma_indicator) = effective_figma_correction(&s);
    HudMeasurementFormat {
        unit_suffix,
        rounding: match s.general.rounding_mode {
            RoundingMode::Points => HudRounding::Points,
            RoundingMode::PointsRounded => HudRounding::PointsRounded,
            RoundingMode::ScreenPixels => HudRounding::ScreenPixels,
        },
        scale_factor: primary_scale_factor(),
        wh_indicators: s.general.display_wh_indicators,
        aspect_in_area: s.general.aspect_in_area_tool,
        aspect_in_distance: s.general.aspect_in_distance_tool,
        aspect_mode: s.general.aspect_mode,
        dimension_divisor,
        canvas_coordinates: figma_indicator.is_some(),
    }
}

fn scale_factor_lock() -> &'static std::sync::Mutex<f64> {
    use std::sync::{Mutex, OnceLock};
    static CELL: OnceLock<Mutex<f64>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(1.0))
}

fn primary_scale_factor() -> f64 {
    *scale_factor_lock().lock().unwrap()
}

fn set_primary_scale_factor(s: f64) {
    *scale_factor_lock().lock().unwrap() = s;
}

/// When `general.freeze_screen` is off, pull the latest frame from
/// the platform so edge detection follows live content. No-op in the
/// default frozen mode (the user explicitly refreshes via the R key).
/// Errors are logged at debug — a transient capture miss just leaves
/// the previous frame in place for this redraw.
///
/// Pull the latest frame from the background capture worker into
/// `frozen_frame` if one is ready. Non-blocking — when the worker
/// hasn't produced a new frame since the last pull, the call is
/// effectively free and `frozen_frame` keeps its previous value
/// (which edge detection then uses against a slightly older snapshot,
/// invisible to the user during normal measuring).
///
/// In freeze-screen mode `capture_worker` is `None`; the call is a
/// no-op and `frozen_frame` stays pinned to the snapshot captured at
/// measurement-mode entry. The R-shortcut handler and
/// `toggle_measurement`'s entry path still use synchronous
/// `capture_screen_native` calls — those are explicit user-initiated
/// captures, not the hot path the worker exists to unblock.
fn refresh_frame_if_live(
    capture_worker: Option<&CaptureWorker>,
    frozen_frame: &mut Option<NativeFrame>,
) {
    if let Some(worker) = capture_worker {
        if let Some(frame) = worker.try_latest_frame() {
            *frozen_frame = Some(frame);
        }
    }
}

/// Cadence at which the live-mode capture worker calls
/// `CGWindowListCreateImage`. 100 ms keeps edge detection's input
/// fresh within ~one cursor-trail distance while leaving the
/// capture thread spending most of its time idle. The capture itself
/// is 30–60 ms on a 2× Retina display, so 100 ms is also the natural
/// floor — going lower would just back-pressure on the previous
/// capture's tail.
const LIVE_CAPTURE_INTERVAL: Duration = Duration::from_millis(100);

/// Pull the currently-configured guide color + measurement format
/// from settings and write them into a freshly-built `Hud`. Called
/// at every refresh_hud branch so the live HUD reflects prefs
/// changes the moment the daemon's IPC reload finishes.
fn populate_hud_appearance(hud: &mut Hud, alt_held: bool) {
    let s = current_settings();
    let g = s.appearance.guide_color;
    hud.guide_color = PlatColor::rgba(g.r, g.g, g.b, g.a);
    let ag = s.appearance.alternative_guide_color;
    hud.alternative_guide_color = PlatColor::rgba(ag.r, ag.g, ag.b, ag.a);
    let p = s.appearance.primary_color;
    hud.primary_fg = PlatColor::rgba(p.r, p.g, p.b, p.a);
    let a = s.appearance.alternative_color;
    hud.alternate_fg = PlatColor::rgba(a.r, a.g, a.b, a.a);
    let unit_suffix = if s.general.display_units {
        "px".to_string()
    } else {
        String::new()
    };
    let (dimension_divisor, corner_indicator) = effective_figma_correction(&s);
    hud.measurement_format = HudMeasurementFormat {
        unit_suffix,
        rounding: match s.general.rounding_mode {
            RoundingMode::Points => HudRounding::Points,
            RoundingMode::PointsRounded => HudRounding::PointsRounded,
            RoundingMode::ScreenPixels => HudRounding::ScreenPixels,
        },
        scale_factor: primary_scale_factor(),
        wh_indicators: s.general.display_wh_indicators,
        aspect_in_area: s.general.aspect_in_area_tool,
        aspect_in_distance: s.general.aspect_in_distance_tool,
        aspect_mode: s.general.aspect_mode,
        dimension_divisor,
        canvas_coordinates: corner_indicator.is_some(),
    };
    // Momentary cursor-hide: holding ALT suppresses Vernier's own
    // crosshair so the user can read the pixels under it when
    // measuring very small things. The system pointer hide is
    // handled separately (see `want_system_pointer` in the pointer
    // handler so the OS cursor goes away too).
    hud.show_cursor = s.general.show_cursor && !alt_held;
    hud.corner_indicator = corner_indicator;
}

/// XDG data dir (`$XDG_DATA_HOME` with `~/.local/share` fallback).
fn xdg_data_dir() -> Result<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .context("no XDG_DATA_HOME or HOME")
}

/// PNG sizes dropped into the XDG hicolor theme. Mirrors the set
/// the AUR package installs from the repo-root `assets/icons/hicolor`
/// tree, so a `cargo install`ed binary integrates identically.
const APP_ICON_SIZES: &[u32] = &[16, 22, 24, 32, 48, 64, 128, 256, 512];

/// Drop the procedural app icon into the XDG hicolor theme: a PNG at
/// each size in [`APP_ICON_SIZES`] under `<size>x<size>/apps/`, plus
/// the scalable SVG under `scalable/apps/`. Both desktop entries
/// reference `Icon=` by the absolute 256×256 path (returned here),
/// so launchers resolve it even on systems without an `index.theme`;
/// the rest of the tree lets theme-aware launchers pick a crisper
/// size. Idempotent — overwritten on every daemon start.
fn ensure_app_icons() -> Result<PathBuf> {
    let hicolor = xdg_data_dir()?.join("icons/hicolor");
    for &size in APP_ICON_SIZES {
        let dir = hicolor.join(format!("{size}x{size}/apps"));
        std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        let path = dir.join("vernier.png");
        let rgba = vernier_platform::render_app_icon_rgba(size);
        let img = image::RgbaImage::from_raw(size, size, rgba)
            .ok_or_else(|| anyhow::anyhow!("RgbaImage::from_raw ({size}px)"))?;
        img.save(&path)
            .with_context(|| format!("write {}", path.display()))?;
    }
    let svg_dir = hicolor.join("scalable/apps");
    std::fs::create_dir_all(&svg_dir).with_context(|| format!("create {}", svg_dir.display()))?;
    let svg_path = svg_dir.join("vernier.svg");
    std::fs::write(&svg_path, vernier_platform::app_icon_svg())
        .with_context(|| format!("write {}", svg_path.display()))?;
    Ok(hicolor.join("256x256/apps/vernier.png"))
}

/// Write the application desktop entry (`vernier.desktop`) to
/// `$XDG_DATA_HOME/applications` so app launchers (walker, rofi,
/// the GNOME activity overview, …) find it. Idempotent — overwritten
/// each daemon start so changes to the binary path show up. Exec
/// runs `vernier prefs` so launching from a UI surfaces the
/// preferences window rather than starting a second daemon. Icon
/// uses the absolute path to the PNG we just dropped, so launchers
/// pick it up even on systems without an `index.theme`.
fn ensure_application_desktop_file(icon_path: Option<&Path>) -> Result<()> {
    let dir = xdg_data_dir()?.join("applications");
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let path = dir.join("vernier.desktop");
    let exe = std::env::current_exe()
        .context("current_exe")?
        .display()
        .to_string();
    let icon = icon_path
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "vernier".into());
    let body = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Vernier\n\
         GenericName=Measurement Overlay\n\
         Comment=Cross-platform measurement overlay\n\
         Icon={icon}\n\
         Exec={exe} prefs\n\
         Terminal=false\n\
         Categories=Utility;Graphics;\n\
         Keywords=measure;ruler;pixel;design;screenshot;\n\
         StartupNotify=false\n"
    );
    std::fs::write(&path, body).with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

/// Helper: read the PNG path the daemon just installed, fall back
/// to `Icon=vernier` (XDG name lookup) if it isn't present.
fn icon_path_for_desktop_entries() -> Option<PathBuf> {
    let p = xdg_data_dir()
        .ok()?
        .join("icons/hicolor/256x256/apps/vernier.png");
    if p.exists() { Some(p) } else { None }
}

/// `install-desktop` subcommand: drop the app icons + desktop entry
/// into `$XDG_DATA_HOME` and exit, without starting the daemon. The
/// daemon does this once on first launch (see
/// `ensure_first_launch_install`), so this is the explicit / forced
/// path for re-running it or for users who haven't started the
/// daemon yet.
fn run_install_desktop() -> Result<()> {
    let icon = ensure_app_icons().context("install app icons")?;
    ensure_application_desktop_file(Some(&icon)).context("install desktop entry")?;
    // Mark the first-launch step as done so the daemon doesn't re-do
    // it on the next start.
    if let Ok(marker) = first_launch_marker_path() {
        let _ = write_first_launch_marker(&marker);
    }
    let data = xdg_data_dir()?;
    println!("Installed Vernier desktop integration:");
    println!(
        "  desktop entry  {}",
        data.join("applications/vernier.desktop").display()
    );
    println!("  icons          {}/", data.join("icons/hicolor").display());
    println!();
    println!("Vernier should now appear in your application launcher.");
    Ok(())
}

/// Drop the icons + desktop entry into `$XDG_DATA_HOME` on the first
/// launch only, recording a marker in `$XDG_STATE_HOME/vernier/` so
/// it never repeats. Skipped inside Flatpak (the runtime ships the
/// entry and sandboxed XDG dirs make a user-local copy pointless)
/// and when a system package already provides the entry (the user-
/// local copy would only shadow it). Best-effort throughout: any
/// failure is logged but never breaks startup — `install-desktop`
/// remains the loud / explicit retry path.
fn ensure_first_launch_install() {
    if std::env::var_os("FLATPAK_ID").is_some() {
        return;
    }

    let Ok(marker) = first_launch_marker_path() else {
        return;
    };
    if marker.exists() {
        return;
    }

    // If the user already ran `install-desktop`, treat the entry as
    // already-installed and just record the marker.
    let user_entry_exists = xdg_data_dir()
        .ok()
        .map(|d| d.join("applications/vernier.desktop").exists())
        .unwrap_or(false);
    if user_entry_exists {
        let _ = write_first_launch_marker(&marker);
        return;
    }

    // A system package (AUR / distro) authoritatively provides the
    // entry — installing a user-local copy would only shadow it.
    if packaged_entry_exists() {
        let _ = write_first_launch_marker(&marker);
        return;
    }

    let icon_path = match ensure_app_icons() {
        Ok(p) => Some(p),
        Err(e) => {
            log::warn!("app icon: {e:#}");
            None
        }
    };
    if let Err(e) = ensure_application_desktop_file(icon_path.as_deref()) {
        log::warn!("desktop entry: {e:#}");
        return;
    }

    let _ = write_first_launch_marker(&marker);
}

fn first_launch_marker_path() -> Result<PathBuf> {
    let state = std::env::var_os("XDG_STATE_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .context("neither XDG_STATE_HOME nor HOME is set")?;
    Ok(state.join("vernier").join("desktop-install-done"))
}

fn write_first_launch_marker(marker: &Path) -> Result<()> {
    if let Some(parent) = marker.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    std::fs::write(
        marker,
        "Vernier ran its one-time first-launch desktop integration.\n",
    )
    .with_context(|| format!("write {}", marker.display()))?;
    Ok(())
}

/// True if some system XDG data dir already provides our desktop
/// entry — typically an AUR / distro package's `/usr/share/applications`.
fn packaged_entry_exists() -> bool {
    let dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".to_string());
    std::env::split_paths(&dirs).any(|d| d.join("applications/vernier.desktop").is_file())
}

/// An external CLI tool Vernier shells out to for an optional
/// feature. Absence degrades that feature gracefully rather than
/// breaking the daemon, so these are reported, never required.
#[cfg(target_os = "linux")]
struct ExternalTool {
    /// Executable name looked up on `$PATH`.
    binary: &'static str,
    /// Arch package that provides it (names vary on other distros).
    arch_pkg: &'static str,
    /// What stops working when it's missing.
    enables: &'static str,
}

#[cfg(target_os = "linux")]
const EXTERNAL_TOOLS: &[ExternalTool] = &[
    ExternalTool {
        binary: "grim",
        arch_pkg: "grim",
        enables: "fresh Wayland measurement capture (required) and held-rect screenshots",
    },
    ExternalTool {
        binary: "slurp",
        arch_pkg: "slurp",
        enables: "region selection for the external-screenshot shortcut",
    },
    ExternalTool {
        binary: "wl-copy",
        arch_pkg: "wl-clipboard",
        enables: "copying screenshots / measurements to the clipboard",
    },
    ExternalTool {
        binary: "notify-send",
        arch_pkg: "libnotify",
        enables: "post-capture notifications",
    },
];

/// True if `name` resolves to an executable file on `$PATH`.
#[cfg(target_os = "linux")]
fn binary_on_path(name: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        std::fs::metadata(dir.join(name))
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    })
}

/// Whether any installed `*.portal` file advertises the
/// `GlobalShortcuts` interface. A filesystem probe of the XDG data
/// dirs — cheaper than a D-Bus round-trip, and enough to tell the
/// user whether a capable portal backend is installed.
#[cfg(target_os = "linux")]
fn global_shortcuts_portal_present() -> bool {
    let dirs =
        std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    dirs.split(':')
        .map(|d| PathBuf::from(d).join("xdg-desktop-portal/portals"))
        .filter_map(|d| std::fs::read_dir(d).ok())
        .flatten()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().map(|x| x == "portal").unwrap_or(false))
        .any(|e| {
            std::fs::read_to_string(e.path())
                .map(|c| c.contains("GlobalShortcuts"))
                .unwrap_or(false)
        })
}

/// Log a single warning naming any external tools missing from
/// `$PATH`, so a `cargo install`ed binary on a bare system surfaces
/// the gap instead of silently dropping features. Called once on
/// daemon start.
#[cfg(target_os = "linux")]
fn warn_missing_external_tools() {
    let missing: Vec<&str> = EXTERNAL_TOOLS
        .iter()
        .filter(|t| !binary_on_path(t.binary))
        .map(|t| t.binary)
        .collect();
    if !missing.is_empty() {
        log::warn!(
            "external tools not on PATH: {} — related capture/clipboard/\
             notification features are disabled; run `vernier doctor` for details",
            missing.join(", ")
        );
    }
}

/// `doctor` subcommand: probe for the external tools and
/// the `GlobalShortcuts` portal, then print a report. Everything it
/// checks degrades gracefully, so it always exits 0 — it's a hint,
/// not a gate.
#[cfg(target_os = "linux")]
fn run_doctor() -> Result<()> {
    println!("Vernier external-dependency check\n");
    let mut missing = 0;
    for t in EXTERNAL_TOOLS {
        if binary_on_path(t.binary) {
            println!("  ok       {:<12} {}", t.binary, t.enables);
        } else {
            missing += 1;
            println!("  MISSING  {:<12} {}", t.binary, t.enables);
            println!(
                "           → install `{}` (Arch; package name varies by distro)",
                t.arch_pkg
            );
        }
    }
    if global_shortcuts_portal_present() {
        println!(
            "  ok       {:<12} GlobalShortcuts portal (compositor-agnostic hotkey)",
            "portal"
        );
    } else {
        missing += 1;
        println!(
            "  MISSING  {:<12} no GlobalShortcuts portal backend detected",
            "portal"
        );
        println!("           → install an xdg-desktop-portal backend implementing");
        println!("             GlobalShortcuts, e.g. xdg-desktop-portal-hyprland");
        println!("             (not needed on Hyprland — Vernier binds the key directly)");
    }
    println!();
    if missing == 0 {
        println!("All external tools present.");
    } else {
        println!("{missing} item(s) missing — the related features stay disabled until installed.");
    }
    Ok(())
}

/// macOS / other: capture, clipboard and hotkeys all go through
/// native APIs, so there are no optional CLI tools to check.
#[cfg(not(target_os = "linux"))]
fn run_doctor() -> Result<()> {
    println!("On this platform Vernier uses native capture APIs — no optional CLI tools to check.");
    Ok(())
}

/// Write or remove `~/.config/autostart/vernier.desktop` depending
/// on the user's `general.launch_at_login` preference. Idempotent.
fn apply_autostart(general: &vernier_core::GeneralSettings) -> Result<()> {
    let dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .context("no XDG_CONFIG_HOME or HOME")?
        .join("autostart");
    let path = dir.join("vernier.desktop");
    if general.launch_at_login {
        std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        let exe = std::env::current_exe()
            .context("current_exe")?
            .display()
            .to_string();
        let icon = icon_path_for_desktop_entries()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "vernier".into());
        let body = format!(
            "[Desktop Entry]\nType=Application\nName=Vernier\n\
             Comment=Measurement overlay\n\
             Icon={icon}\n\
             Exec={exe}\nTerminal=false\n\
             Categories=Utility;\nX-GNOME-Autostart-enabled=true\n"
        );
        std::fs::write(&path, body).with_context(|| format!("write {}", path.display()))?;
    } else if path.exists() {
        std::fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
    }
    Ok(())
}

/// True when launched inside a Hyprland session (env var set by
/// the compositor on each spawned client).
fn is_hyprland_session() -> bool {
    std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some()
}

/// Recursively search the user's Hyprland config tree
/// (`$XDG_CONFIG_HOME/hypr` with `~/.config/hypr` fallback) for a
/// `bind*` line that runs `vernier toggle`. Returns the path of
/// the first match. Used to warn the user that a static line is
/// shadowing the prefs-managed shortcut.
fn static_vernier_bind_in_hypr_config() -> Option<std::path::PathBuf> {
    let dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config")))
        .map(|d| d.join("hypr"))?;
    if !dir.is_dir() {
        return None;
    }
    let mut stack = vec![dir];
    while let Some(d) = stack.pop() {
        let entries = match std::fs::read_dir(&d) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let ty = match entry.file_type() {
                Ok(t) => t,
                Err(_) => continue,
            };
            if ty.is_dir() {
                stack.push(path);
                continue;
            }
            if ty.is_file()
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|s| s == "conf")
                    .unwrap_or(false)
            {
                if let Ok(text) = std::fs::read_to_string(&path) {
                    for line in text.lines() {
                        let trimmed = line.trim_start();
                        if !trimmed.starts_with("bind") || trimmed.starts_with('#') {
                            continue;
                        }
                        if trimmed.contains("vernier toggle") || trimmed.contains("vernier") {
                            return Some(path);
                        }
                    }
                }
            }
        }
    }
    None
}

/// Convert an `Accelerator` to the `(MODS, KEY)` pair Hyprland's
/// `bind`/`unbind` keywords expect. Modifier order is the
/// canonical Hyprland one (`SUPER CTRL ALT SHIFT`).
fn accel_to_hyprland(accel: &Accelerator) -> (String, String) {
    use vernier_platform::{Key, Modifiers};
    let mut mods: Vec<&str> = Vec::new();
    if accel.modifiers.contains(Modifiers::META) {
        mods.push("SUPER");
    }
    if accel.modifiers.contains(Modifiers::CTRL) {
        mods.push("CTRL");
    }
    if accel.modifiers.contains(Modifiers::ALT) {
        mods.push("ALT");
    }
    if accel.modifiers.contains(Modifiers::SHIFT) {
        mods.push("SHIFT");
    }
    let key = match accel.key {
        Key::Char(c) => c.to_ascii_uppercase().to_string(),
        Key::F(n) => format!("F{n}"),
        Key::Escape => "Escape".to_string(),
        Key::Enter => "Return".to_string(),
        Key::Space => "Space".to_string(),
        Key::Tab => "Tab".to_string(),
        Key::Backspace => "BackSpace".to_string(),
        Key::Delete => "Delete".to_string(),
        Key::Up => "Up".to_string(),
        Key::Down => "Down".to_string(),
        Key::Left => "Left".to_string(),
        Key::Right => "Right".to_string(),
    };
    (mods.join(" "), key)
}

/// Convert an `Accelerator` to the `MOD + MOD + KEY` string Hyprland's
/// Lua config manager expects for `hl.bind`/`hl.unbind`
/// (e.g. `"SUPER + CTRL + ALT + SHIFT + F"`). Reuses the canonical
/// modifier ordering and key naming of [`accel_to_hyprland`].
fn accel_to_hyprland_lua(accel: &Accelerator) -> String {
    let (mods, key) = accel_to_hyprland(accel);
    if mods.is_empty() {
        key
    } else {
        // `accel_to_hyprland` space-joins modifiers; Lua wants ` + `.
        format!("{} + {}", mods.replace(' ', " + "), key)
    }
}

/// Run `hyprctl [-i <sig>] <args...>` and capture its output.
fn hyprctl_cmd(instance: Option<&str>, args: &[&str]) -> std::io::Result<std::process::Output> {
    let mut cmd = std::process::Command::new("hyprctl");
    if let Some(sig) = instance {
        cmd.args(["-i", sig]);
    }
    cmd.args(args);
    cmd.output()
}

/// True when hyprctl reports that it applied a command, which it does by
/// answering `ok`. The exit status alone proves nothing: hyprctl also
/// exits 0 for a request the running Hyprland rejects or doesn't know.
/// A Hyprland whose config is Lua answers `keyword` that way — with
/// `keyword can't work with non-legacy parsers. Use eval.` or, from
/// 0.57, `unknown request` — so matching on the wording of the refusal
/// breaks whenever it changes.
fn hyprctl_applied(out: &std::process::Output) -> bool {
    out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "ok"
}

#[cfg(all(test, unix))]
mod hyprctl_reply_tests {
    use super::hyprctl_applied;
    use std::os::unix::process::ExitStatusExt;
    use std::process::{ExitStatus, Output};

    fn reply(exit_code: i32, stdout: &str) -> Output {
        Output {
            // A raw wait status carries the exit code in its high byte.
            status: ExitStatus::from_raw(exit_code << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        }
    }

    #[test]
    fn only_an_ok_reply_counts_as_applied() {
        assert!(hyprctl_applied(&reply(0, "ok\n")));
    }

    #[test]
    fn a_refused_keyword_is_not_applied_even_though_hyprctl_exits_zero() {
        // Hyprland 0.57 with a Lua config.
        assert!(!hyprctl_applied(&reply(0, "unknown request\n")));
        // Hyprland 0.56 with a Lua config.
        assert!(!hyprctl_applied(&reply(
            0,
            "keyword can't work with non-legacy parsers. Use eval.\n"
        )));
    }

    #[test]
    fn a_failed_eval_is_not_applied() {
        assert!(!hyprctl_applied(&reply(
            7,
            "error: attempt to call a nil value\n"
        )));
    }
}

/// Escape a string for embedding inside a Lua double-quoted literal.
fn lua_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Register the toggle accelerator as a runtime Hyprland bind
/// that runs `vernier toggle` (the IPC client command). Returns
/// `false` if the spawn or hyprctl call failed.
fn register_hyprland_toggle(accel: &Accelerator) -> bool {
    register_hyprland_toggle_for(accel, None)
}

/// Register the toggle bind, optionally targeting a specific Hyprland
/// instance via `hyprctl --instance <sig>`. The bind watcher uses
/// this to address a freshly-spawned Hyprland whose instance signature
/// differs from the one in our process's environment.
fn register_hyprland_toggle_for(accel: &Accelerator, instance: Option<&str>) -> bool {
    let exe = std::env::current_exe()
        .ok()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "vernier".to_string());
    let (mods, key) = accel_to_hyprland(accel);
    // Unbind first so successive registers (initial + watcher
    // reconnect + configreloaded re-apply) collapse to exactly one
    // bind instead of stacking. `keyword unbind` is a no-op when
    // nothing's bound.
    let unbind_arg = format!("unbind = {mods}, {key}");
    let _ = hyprctl_cmd(instance, &["keyword", &unbind_arg]);
    let arg = format!("bind = {mods}, {key}, exec, {exe} toggle");
    match hyprctl_cmd(instance, &["keyword", &arg]) {
        Ok(out) if hyprctl_applied(&out) => {
            log::info!(
                "hyprctl bind: {mods}, {key} → {exe} toggle ({})",
                accel.to_string_key()
            );
            true
        }
        // Not applied. A Hyprland whose config is Lua doesn't take
        // `keyword`, so register the bind through the `hl.bind` Lua API
        // via `hyprctl eval` instead.
        Ok(out) => {
            let registered = register_hyprland_toggle_via_eval(accel, &exe, instance);
            if !registered {
                log::warn!(
                    "hyprctl keyword bind was not applied either: exit={:?} stdout={} stderr={}",
                    out.status.code(),
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr),
                );
            }
            registered
        }
        Err(e) => {
            log::warn!("hyprctl bind spawn: {e:#}");
            false
        }
    }
}

/// Register the toggle bind through Hyprland's Lua config manager
/// (`hyprctl eval` + the `hl.bind` API). The counterpart to the legacy
/// `keyword` path, used when `~/.config/hypr` is a Lua config. Unbinds
/// then binds in one eval so repeated calls don't stack duplicates.
fn register_hyprland_toggle_via_eval(
    accel: &Accelerator,
    exe: &str,
    instance: Option<&str>,
) -> bool {
    let keys = accel_to_hyprland_lua(accel);
    let cmd = format!("{exe} toggle");
    let lua = format!(
        "hl.unbind(\"{k}\"); hl.bind(\"{k}\", hl.dsp.exec_cmd(\"{c}\"), {{description = \"Vernier toggle\"}})",
        k = lua_escape(&keys),
        c = lua_escape(&cmd),
    );
    match hyprctl_cmd(instance, &["eval", &lua]) {
        Ok(out) if hyprctl_applied(&out) => {
            log::info!(
                "hyprctl eval hl.bind: {keys} → {exe} toggle ({})",
                accel.to_string_key()
            );
            true
        }
        Ok(out) => {
            log::warn!(
                "hyprctl eval hl.bind exit={:?} stdout={} stderr={}",
                out.status.code(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
            false
        }
        Err(e) => {
            log::warn!("hyprctl eval spawn: {e:#}");
            false
        }
    }
}

/// Drop a previously-registered runtime bind so it doesn't pile up
/// across reloads. Best-effort — Hyprland tolerates duplicates and
/// unbind-on-not-bound is a no-op.
fn unregister_hyprland_toggle(accel: &Accelerator) -> bool {
    let (mods, key) = accel_to_hyprland(accel);
    let arg = format!("unbind = {mods}, {key}");
    match hyprctl_cmd(None, &["keyword", &arg]) {
        Ok(out) if hyprctl_applied(&out) => true,
        // Not applied: with a Lua config `keyword` is refused, so drop
        // the bind via the `hl.unbind` Lua API instead (mirrors the
        // register path).
        Ok(_) => {
            let keys = accel_to_hyprland_lua(accel);
            let lua = format!("hl.unbind(\"{}\")", lua_escape(&keys));
            let _ = hyprctl_cmd(None, &["eval", &lua]);
            true
        }
        Err(e) => {
            log::warn!("hyprctl unbind spawn: {e:#}");
            false
        }
    }
}

/// Resolve the toggle accelerator from the cached settings. Returns
/// `None` when `shortcuts.toggle` is empty or unparseable, which is
/// the same as "no hotkey registered" at startup.
fn current_toggle_accel() -> Option<Accelerator> {
    let s = current_settings();
    if s.shortcuts.toggle.trim().is_empty() {
        return None;
    }
    Accelerator::parse(&s.shortcuts.toggle)
}

/// Whether a Hyprland socket is live. A unix socket *file* lingers
/// on disk after its listener process exits, so presence is not
/// liveness — only a successful connect proves the instance is up.
fn hypr_socket_live(sock: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(sock).is_ok()
}

/// Locate the live Hyprland instance: prefer `HYPRLAND_INSTANCE_SIGNATURE`
/// from our process env when its `.socket2.sock` still accepts a
/// connection; otherwise fall back to the most recently-modified
/// instance directory under `$XDG_RUNTIME_DIR/hypr/` whose socket is
/// live. The fallback handles the case where Hyprland restarted while
/// our daemon kept running, leaving a stale env var (and a stale
/// socket file on disk). Returns `(signature, path/to/.socket2.sock)`.
fn current_hyprland_instance() -> Option<(String, PathBuf)> {
    let xdg = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)?;
    let hypr_dir = xdg.join("hypr");
    if let Some(sig_os) = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE") {
        let sock = hypr_dir.join(&sig_os).join(".socket2.sock");
        if hypr_socket_live(&sock) {
            return Some((sig_os.to_string_lossy().into_owned(), sock));
        }
    }
    let mut newest: Option<(std::time::SystemTime, String, PathBuf)> = None;
    for entry in std::fs::read_dir(&hypr_dir).ok()?.flatten() {
        let dir = entry.path();
        let sock = dir.join(".socket2.sock");
        if !hypr_socket_live(&sock) {
            continue;
        }
        let mtime = match entry.metadata().and_then(|m| m.modified()) {
            Ok(t) => t,
            Err(_) => continue,
        };
        let sig = entry.file_name().to_string_lossy().into_owned();
        if newest.as_ref().is_none_or(|(t, _, _)| mtime > *t) {
            newest = Some((mtime, sig, sock));
        }
    }
    newest.map(|(_, sig, sock)| (sig, sock))
}

/// Background thread that follows Hyprland's event socket and
/// re-applies our `hyprctl bind` whenever the bind would otherwise
/// be lost: on every successful socket connect (covers fresh
/// daemon-launch and Hyprland restart), and on every `configreloaded`
/// event (covers `hyprctl reload`, which wipes runtime binds).
///
/// The thread loops forever. On socket EOF / read error / disconnect
/// it sleeps briefly and tries to discover the current Hyprland
/// instance again — so a Hyprland restart that changes the
/// `HYPRLAND_INSTANCE_SIGNATURE` is followed transparently as long as
/// our process can read `$XDG_RUNTIME_DIR/hypr/`.
fn spawn_hyprland_bind_watcher() {
    use std::io::{BufRead, BufReader};
    use std::time::Duration;
    std::thread::Builder::new()
        .name("vernier-hypr-bind-watcher".into())
        .spawn(|| {
            let mut last_sig = String::new();
            loop {
                let (sig, sock_path) = match current_hyprland_instance() {
                    Some(v) => v,
                    None => {
                        std::thread::sleep(Duration::from_secs(2));
                        continue;
                    }
                };
                let stream = match std::os::unix::net::UnixStream::connect(&sock_path) {
                    Ok(s) => s,
                    Err(e) => {
                        log::debug!("hypr socket2 connect ({}): {e}", sock_path.display());
                        std::thread::sleep(Duration::from_secs(2));
                        continue;
                    }
                };
                let new_instance = sig != last_sig;
                if new_instance {
                    log::info!("hypr socket2 connected (instance {sig})");
                    last_sig = sig.clone();
                }
                // Fresh connect = good moment to (re)apply the bind.
                // Either we just started and need it, or Hyprland came
                // back from a restart and lost everything.
                if let Some(accel) = current_toggle_accel() {
                    register_hyprland_toggle_for(&accel, Some(&sig));
                }
                let reader = BufReader::new(stream);
                for line in reader.lines() {
                    let Ok(line) = line else { break };
                    if line.starts_with("configreloaded>>") {
                        log::info!("hyprland configreloaded — re-applying vernier toggle bind");
                        if let Some(accel) = current_toggle_accel() {
                            register_hyprland_toggle_for(&accel, Some(&sig));
                        }
                    }
                }
                // Reader returned EOF / error — Hyprland likely
                // restarted or the socket was closed. Force a fresh
                // instance lookup on the next iteration.
                last_sig.clear();
                std::thread::sleep(Duration::from_millis(500));
            }
        })
        .ok();
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ActiveWindow {
    class: String,
    title: String,
}

/// Last-known focused window from Hyprland's event stream. Updated by
/// `spawn_active_window_watcher`; read by the HUD code path to decide
/// whether Figma zoom-correction should fire.
fn active_window_lock() -> &'static std::sync::RwLock<ActiveWindow> {
    static SLOT: std::sync::OnceLock<std::sync::RwLock<ActiveWindow>> = std::sync::OnceLock::new();
    SLOT.get_or_init(|| std::sync::RwLock::new(ActiveWindow::default()))
}

fn current_active_window() -> ActiveWindow {
    active_window_lock()
        .read()
        .map(|g| g.clone())
        .unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ActiveWindowEvent {
    Replace(ActiveWindow),
    Refresh,
}

/// Parse only the Hyprland events that can change the active window's class or
/// title. Browser tab switches often keep the same Wayland window and emit a
/// title event instead of `activewindow`, so those events require a fresh
/// authoritative `hyprctl activewindow` query.
fn parse_active_window_event(line: &str) -> Option<ActiveWindowEvent> {
    if let Some(rest) = line.strip_prefix("activewindow>>") {
        // Titles can contain commas, so split on the first one only.
        let (class, title) = match rest.split_once(',') {
            Some((class, title)) => (class.to_string(), title.to_string()),
            None => (rest.to_string(), String::new()),
        };
        return Some(ActiveWindowEvent::Replace(ActiveWindow { class, title }));
    }
    if line.starts_with("windowtitle>>") || line.starts_with("windowtitlev2>>") {
        return Some(ActiveWindowEvent::Refresh);
    }
    None
}

fn cache_active_window(window: ActiveWindow) {
    if let Ok(mut cached) = active_window_lock().write() {
        *cached = window;
    }
}

fn focused_app_lock() -> &'static std::sync::RwLock<Option<vernier_platform::AppIdentity>> {
    static SLOT: std::sync::OnceLock<std::sync::RwLock<Option<vernier_platform::AppIdentity>>> =
        std::sync::OnceLock::new();
    SLOT.get_or_init(|| std::sync::RwLock::new(None))
}

fn current_focused_app() -> Option<vernier_platform::AppIdentity> {
    focused_app_lock().read().ok().and_then(|app| app.clone())
}

/// Whether a frontmost-app identity is Vernier itself: matched by
/// bundle ID (macOS bundle or Flatpak app id) or by the executable
/// path of this very process.
#[cfg(target_os = "macos")]
fn identity_is_vernier(app: &vernier_platform::AppIdentity) -> bool {
    if app.id.eq_ignore_ascii_case("com.jondkinney.vernier")
        || app.id.eq_ignore_ascii_case("com.usevernier.Vernier")
    {
        return true;
    }
    let Some(executable) = app.executable.as_deref() else {
        return false;
    };
    std::env::current_exe()
        .ok()
        .is_some_and(|own| own.as_path() == std::path::Path::new(executable))
}

/// Poll the native frontmost-application API on macOS. Vernier's
/// overlay windows are non-activating, so Figma Desktop remains the
/// frontmost application while the user measures over it.
#[cfg(target_os = "macos")]
fn spawn_focused_app_watcher(platform: Arc<dyn Platform>) {
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if STARTED
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        )
        .is_err()
    {
        return;
    }
    if let Err(e) = std::thread::Builder::new()
        .name("vernier-focused-app".into())
        .spawn(move || {
            loop {
                if !current_settings().integrations.figma_zoom_correction {
                    if let Ok(mut cached) = focused_app_lock().write() {
                        *cached = None;
                    }
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                }
                match platform.focused_app() {
                    Ok(app) => {
                        // Vernier's own overlay takes key focus during a
                        // measurement session and can remain the frontmost
                        // app after it ends. For the "is the user in
                        // Figma?" question Vernier is transparent: keep
                        // the previous real application instead.
                        let is_self = app.as_ref().is_some_and(identity_is_vernier);
                        if !is_self {
                            if let Ok(mut cached) = focused_app_lock().write() {
                                *cached = app;
                            }
                        }
                    }
                    Err(e) => {
                        // Do not retain a possibly-Figma identity after
                        // focus discovery fails; false negatives are safer
                        // than scaling another application's measurements.
                        if let Ok(mut cached) = focused_app_lock().write() {
                            *cached = None;
                        }
                        log::debug!("figma focus watcher: {e}");
                    }
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        })
    {
        STARTED.store(false, std::sync::atomic::Ordering::Release);
        log::warn!("spawn Figma focused-app watcher: {e}");
    }
}

/// Subscribe to Hyprland's `socket2.sock` event stream and keep
/// `active_window_lock()` in sync with active-window and title events.
/// The daemon uses this read-only — there's no main-thread blocking on
/// the cache, so a sluggish Hyprland event stream just delays the
/// Figma-detection decision by one frame.
fn spawn_active_window_watcher() {
    use std::io::{BufRead, BufReader};
    use std::time::Duration;
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if STARTED
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        )
        .is_err()
    {
        return;
    }
    if let Err(e) = std::thread::Builder::new()
        .name("vernier-active-window".into())
        .spawn(|| {
            loop {
                if !current_settings().integrations.figma_zoom_correction {
                    cache_active_window(ActiveWindow::default());
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                }
                let path = match current_hyprland_instance() {
                    Some((_, p)) => p,
                    None => {
                        std::thread::sleep(Duration::from_secs(2));
                        continue;
                    }
                };
                let stream = match std::os::unix::net::UnixStream::connect(&path) {
                    Ok(s) => s,
                    Err(_) => {
                        std::thread::sleep(Duration::from_secs(2));
                        continue;
                    }
                };
                // Prime the cache on (re)connect — without this, the
                // first poll after Hyprland restart still sees the old
                // window class.
                if let Some(initial) = read_active_window_via_hyprctl() {
                    cache_active_window(initial);
                }
                let reader = BufReader::new(stream);
                for line in reader.lines() {
                    let Ok(line) = line else { break };
                    if !current_settings().integrations.figma_zoom_correction {
                        break;
                    }
                    match parse_active_window_event(&line) {
                        Some(ActiveWindowEvent::Replace(window)) => cache_active_window(window),
                        Some(ActiveWindowEvent::Refresh) => {
                            if let Some(window) = read_active_window_via_hyprctl() {
                                cache_active_window(window);
                            } else {
                                cache_active_window(ActiveWindow::default());
                            }
                        }
                        None => {}
                    }
                }
                // Never retain a Figma title across a compositor restart or a
                // broken event stream. A false negative until reconnect is safer
                // than scaling another application's measurements.
                cache_active_window(ActiveWindow::default());
                std::thread::sleep(Duration::from_millis(500));
            }
        })
    {
        STARTED.store(false, std::sync::atomic::Ordering::Release);
        log::warn!("spawn Figma active-window watcher: {e}");
    }
}

/// One-shot query of the focused window via `hyprctl activewindow`.
/// Used to prime the active-window cache on watcher startup so we
/// don't need a focus event before Figma-detection works.
fn read_active_window_via_hyprctl() -> Option<ActiveWindow> {
    let out = std::process::Command::new("hyprctl")
        .args(["activewindow"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut class = String::new();
    let mut title = String::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("class:") {
            class = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("title:") {
            title = v.trim().to_string();
        }
    }
    Some(ActiveWindow { class, title })
}

/// Resolve the current Figma-correction state from the active window +
/// the bridge's cached zoom + the user's settings. Returns the divisor
/// to apply (1.0 means no correction) and an indicator string for the
/// corner pill (`None` if no correction).
fn configured_figma_window_matches(settings: &Settings, window: &ActiveWindow) -> bool {
    let class_match = settings
        .integrations
        .figma_browser_classes
        .iter()
        .any(|class| class.eq_ignore_ascii_case(&window.class));
    let suffix = &settings.integrations.figma_title_suffix;
    let title_match = !suffix.trim().is_empty()
        && (window.title.ends_with(suffix)
            || (window.class.eq_ignore_ascii_case("chromium")
                && window
                    .title
                    .strip_suffix(" - Chromium")
                    .is_some_and(|title| title.ends_with(suffix))));
    class_match && title_match
}

fn native_figma_app_matches(app: &vernier_platform::AppIdentity) -> bool {
    if app.id.eq_ignore_ascii_case("com.figma.Desktop") {
        return true;
    }
    let executable_is_figma = app
        .executable
        .as_deref()
        .and_then(|path| std::path::Path::new(path).file_name())
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("figma"));
    app.display_name.trim().eq_ignore_ascii_case("figma") && executable_is_figma
}

fn figma_context_is_active(
    settings: &Settings,
    window: &ActiveWindow,
    focused_app: Option<&vernier_platform::AppIdentity>,
) -> bool {
    configured_figma_window_matches(settings, window)
        || focused_app.is_some_and(native_figma_app_matches)
}

/// Correction outcomes, tracked so state transitions (and only
/// transitions — this runs on every HUD redraw) can be logged. The
/// applied percent is part of the state so zoom changes surface too.
#[derive(Debug, Clone, PartialEq, Eq)]
enum FigmaCorrectionState {
    Disabled,
    NoLease,
    NotFocused,
    Applied(i64),
}

fn log_figma_correction_state(state: FigmaCorrectionState) {
    use std::sync::{Mutex, OnceLock};
    static LAST: OnceLock<Mutex<Option<FigmaCorrectionState>>> = OnceLock::new();
    let last = LAST.get_or_init(|| Mutex::new(None));
    let Ok(mut last) = last.lock() else { return };
    if last.as_ref() == Some(&state) {
        return;
    }
    match &state {
        FigmaCorrectionState::Disabled => {
            log::info!("figma correction: disabled in settings")
        }
        FigmaCorrectionState::NoLease => {
            log::info!("figma correction: no fresh plugin lease; measuring screen pixels")
        }
        FigmaCorrectionState::NotFocused => {
            log::info!("figma correction: Figma is not the focused app; measuring screen pixels")
        }
        FigmaCorrectionState::Applied(pct) => {
            log::info!("figma correction: applying canvas zoom {pct}%")
        }
    }
    *last = Some(state);
}

/// Zoom factor plus the `F · <zoom>%` indicator label, when active.
type FigmaCorrection = (f64, Option<String>);

fn current_figma_correction(settings: &Settings) -> FigmaCorrection {
    if !settings.integrations.figma_zoom_correction {
        log_figma_correction_state(FigmaCorrectionState::Disabled);
        return (1.0, None);
    }
    let zoom = match vernier_platform::figma_bridge::current_figma_zoom() {
        Some(z) if z > 0.0 => z,
        _ => {
            log_figma_correction_state(FigmaCorrectionState::NoLease);
            return (1.0, None);
        }
    };
    if !figma_context_is_active(
        settings,
        &current_active_window(),
        current_focused_app().as_ref(),
    ) {
        log_figma_correction_state(FigmaCorrectionState::NotFocused);
        return (1.0, None);
    }
    let pct = (zoom * 100.0).round() as i64;
    log_figma_correction_state(FigmaCorrectionState::Applied(pct));
    (zoom, Some(format!("F \u{00B7} {pct}%")))
}

/// Correction sampled at measurement activation and held for the whole
/// session. The overlay grabs input while measuring, so the first click
/// can make macOS report Vernier as the frontmost app, and an occluded
/// or backgrounded Figma revokes its own zoom lease — but the frozen
/// pixels being measured were captured at the latched zoom, so live
/// re-evaluation mid-session is wrong as well as flaky.
fn figma_correction_latch_lock() -> &'static std::sync::Mutex<Option<FigmaCorrection>> {
    use std::sync::{Mutex, OnceLock};
    static SLOT: OnceLock<Mutex<Option<FigmaCorrection>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

fn latch_figma_correction() {
    let sampled = current_figma_correction(&current_settings());
    match &sampled.1 {
        Some(indicator) => {
            log::info!("figma correction: latched {indicator} for this measurement session")
        }
        None => log::debug!("figma correction: no correction to latch; measuring screen pixels"),
    }
    if let Ok(mut latch) = figma_correction_latch_lock().lock() {
        *latch = Some(sampled);
    }
}

/// Recapture (R) can only happen while the overlay holds input, so a
/// missing live correction usually means Vernier itself has the focus
/// or has occluded Figma. Keep the capture-time correction in that
/// case; adopt the live sample only when it actually carries one.
fn refresh_figma_correction_latch() {
    let sampled = current_figma_correction(&current_settings());
    if let Ok(mut latch) = figma_correction_latch_lock().lock() {
        match (&*latch, &sampled) {
            (Some((_, Some(_))), (_, None)) => {}
            _ => *latch = Some(sampled),
        }
    }
}

fn clear_figma_correction_latch() {
    if let Ok(mut latch) = figma_correction_latch_lock().lock() {
        *latch = None;
    }
}

/// The measurement-session latch when one is set, the live evaluation
/// otherwise (idle and background rendering).
fn effective_figma_correction(settings: &Settings) -> FigmaCorrection {
    if let Ok(latch) = figma_correction_latch_lock().lock() {
        if let Some(latched) = latch.clone() {
            return latched;
        }
    }
    current_figma_correction(settings)
}

#[cfg(test)]
mod figma_activation_tests {
    use super::*;

    /// One combined test: the latch is process-global state, so
    /// asserting its lifecycle in a single test keeps parallel test
    /// threads from interleaving on it.
    #[test]
    fn measurement_latch_overrides_live_correction_until_cleared() {
        let mut settings = Settings::default();
        // Live evaluation must be deterministic here: disabled short-circuits
        // before the bridge and focus globals are consulted.
        settings.integrations.figma_zoom_correction = false;

        clear_figma_correction_latch();
        assert_eq!(effective_figma_correction(&settings), (1.0, None));

        *figma_correction_latch_lock().lock().unwrap() =
            Some((1.9674, Some("F \u{00B7} 197%".into())));
        let (divisor, indicator) = effective_figma_correction(&settings);
        assert_eq!(divisor, 1.9674);
        assert_eq!(indicator.as_deref(), Some("F \u{00B7} 197%"));

        // A recapture with no live correction available (Vernier itself
        // focused, lease revoked) keeps the capture-time latch.
        refresh_figma_correction_latch();
        let (divisor, indicator) = effective_figma_correction(&settings);
        assert_eq!(divisor, 1.9674);
        assert!(indicator.is_some());

        clear_figma_correction_latch();
        assert_eq!(effective_figma_correction(&settings), (1.0, None));
    }

    fn app(id: &str, name: &str, executable: Option<&str>) -> vernier_platform::AppIdentity {
        vernier_platform::AppIdentity {
            id: id.into(),
            display_name: name.into(),
            executable: executable.map(str::to_owned),
        }
    }

    #[test]
    fn hyprland_requires_configured_class_and_figma_title() {
        let settings = Settings::default();
        let figma = ActiveWindow {
            class: "Google-chrome".into(),
            title: "Example Design \u{2013} Figma".into(),
        };
        assert!(figma_context_is_active(&settings, &figma, None));

        let unrelated = ActiveWindow {
            class: "Google-chrome".into(),
            title: "Documentation".into(),
        };
        assert!(!figma_context_is_active(&settings, &unrelated, None));

        let embedded_suffix = ActiveWindow {
            class: "Google-chrome".into(),
            title: "Example Design – Figma – Documentation".into(),
        };
        assert!(!figma_context_is_active(&settings, &embedded_suffix, None,));

        let chromium_branded = ActiveWindow {
            class: "chromium".into(),
            title: "Untitled – Figma - Chromium".into(),
        };
        assert!(figma_context_is_active(&settings, &chromium_branded, None,));

        let wrong_class_for_brand = ActiveWindow {
            class: "Google-chrome".into(),
            title: "Untitled – Figma - Chromium".into(),
        };
        assert!(!figma_context_is_active(
            &settings,
            &wrong_class_for_brand,
            None,
        ));

        let branding_not_terminal = ActiveWindow {
            class: "chromium".into(),
            title: "Untitled – Figma - Chromium – Documentation".into(),
        };
        assert!(!figma_context_is_active(
            &settings,
            &branding_not_terminal,
            None,
        ));

        let embedded_figma = ActiveWindow {
            class: "chromium".into(),
            title: "Untitled – Figma notes - Chromium".into(),
        };
        assert!(!figma_context_is_active(&settings, &embedded_figma, None,));

        let mut empty_suffix = settings.clone();
        empty_suffix.integrations.figma_title_suffix.clear();
        assert!(!figma_context_is_active(&empty_suffix, &figma, None,));
        assert!(!figma_context_is_active(
            &empty_suffix,
            &chromium_branded,
            None,
        ));
    }

    #[test]
    fn macos_accepts_only_a_native_figma_identity() {
        let settings = Settings::default();
        let no_window = ActiveWindow::default();
        let figma = app(
            "com.figma.Desktop",
            "Figma",
            Some("/Applications/Figma.app/Contents/MacOS/Figma"),
        );
        assert!(figma_context_is_active(&settings, &no_window, Some(&figma)));

        let impostor = app("com.example.Figma", "Figma", Some("/usr/bin/not-figma"));
        assert!(!figma_context_is_active(
            &settings,
            &no_window,
            Some(&impostor),
        ));
    }

    #[test]
    fn missing_focus_api_fails_closed() {
        assert!(!figma_context_is_active(
            &Settings::default(),
            &ActiveWindow::default(),
            None,
        ));
    }

    #[test]
    fn parses_hyprland_title_changes_and_titles_with_commas() {
        assert_eq!(
            parse_active_window_event("activewindow>>google-chrome,Diagram, v2 – Vernier – Figma"),
            Some(ActiveWindowEvent::Replace(ActiveWindow {
                class: "google-chrome".into(),
                title: "Diagram, v2 – Vernier – Figma".into(),
            }))
        );
        assert_eq!(
            parse_active_window_event("windowtitle>>0x123"),
            Some(ActiveWindowEvent::Refresh)
        );
        assert_eq!(
            parse_active_window_event("windowtitlev2>>0x123,Untitled – Figma"),
            Some(ActiveWindowEvent::Refresh)
        );
        assert_eq!(parse_active_window_event("workspace>>2"), None);
    }
}

#[derive(Debug, Clone, Default)]
struct ParsedShortcuts {
    clear_and_hide: Option<Accelerator>,
    clear_and_exit: Option<Accelerator>,
    restore: Option<Accelerator>,
    capture: Option<Accelerator>,
    /// Single-modifier "press-and-hold" binding for Crosshair
    /// (alignment) mode. Stored as `Modifiers` (single bit) rather
    /// than `Accelerator` because there's no key — the daemon just
    /// watches whether that modifier is currently held.
    crosshair: Option<vernier_platform::Modifiers>,
    guide_horizontal: Option<Accelerator>,
    guide_vertical: Option<Accelerator>,
    color_toggle: Option<Accelerator>,
    stuck_horizontal: Option<Accelerator>,
    stuck_vertical: Option<Accelerator>,
    refresh_capture: Option<Accelerator>,
    tolerance_up: Option<Accelerator>,
    tolerance_down: Option<Accelerator>,
    bias_cycle: Option<Accelerator>,
    nudge_left: Option<Accelerator>,
    nudge_right: Option<Accelerator>,
    nudge_up: Option<Accelerator>,
    nudge_down: Option<Accelerator>,
    take_normal_screenshot: Option<Accelerator>,
}

fn parse_modifier_only(s: &str) -> Option<vernier_platform::Modifiers> {
    use vernier_platform::Modifiers;
    match s.trim().to_ascii_lowercase().as_str() {
        "shift" => Some(Modifiers::SHIFT),
        "ctrl" | "control" => Some(Modifiers::CTRL),
        "alt" | "opt" | "option" => Some(Modifiers::ALT),
        "super" | "meta" | "cmd" | "command" | "win" => Some(Modifiers::META),
        _ => None,
    }
}

/// True when *exactly* the modifier set `m` is held — no extras. Used
/// for sticky-mode triggers like the Shift-held alignment crosshair,
/// where the user pressing Cmd+Shift+4 (macOS screenshot) shouldn't
/// also trip the alignment lines. A loose "is Shift down?" check
/// would fire on every system shortcut that happens to include Shift.
fn modifier_held(
    m: vernier_platform::Modifiers,
    shift: bool,
    ctrl: bool,
    alt: bool,
    sup: bool,
) -> bool {
    use vernier_platform::Modifiers;
    let want_shift = m == Modifiers::SHIFT;
    let want_ctrl = m == Modifiers::CTRL;
    let want_alt = m == Modifiers::ALT;
    let want_sup = m == Modifiers::META;
    shift == want_shift && ctrl == want_ctrl && alt == want_alt && sup == want_sup
}

#[derive(Debug, Clone, Copy)]
enum NudgeDir {
    Left,
    Right,
    Up,
    Down,
}

/// Sticky nudge target — pinned when a nudge key is first pressed
/// while the cursor was over a held rect. `anchor` is the cursor
/// position at pin time; the selection releases when the mouse
/// moves further than `NUDGE_RELEASE_PX` from it.
#[derive(Debug, Clone, Copy)]
struct NudgeSelection {
    rect_idx: usize,
    anchor: (f64, f64),
}

/// Match `pressed` against any of the four nudge bindings, ignoring
/// SHIFT (which is reserved as the step-multiplier modifier — the
/// caller still reads `shift_held` separately).
fn matches_nudge(pressed: &Option<Accelerator>, accels: &ParsedShortcuts) -> Option<NudgeDir> {
    use vernier_platform::Modifiers;
    let Some(a) = pressed else { return None };
    let stripped = Accelerator {
        modifiers: Modifiers(a.modifiers.0 & !Modifiers::SHIFT.0),
        key: a.key,
    };
    let s = Some(stripped);
    if s == accels.nudge_left {
        Some(NudgeDir::Left)
    } else if s == accels.nudge_right {
        Some(NudgeDir::Right)
    } else if s == accels.nudge_up {
        Some(NudgeDir::Up)
    } else if s == accels.nudge_down {
        Some(NudgeDir::Down)
    } else {
        None
    }
}

/// Nudge a guide by `step` logical px in `dir`. Returns true if the
/// direction matches the guide's free axis (vertical guide → L/R,
/// horizontal guide → U/D); perpendicular nudges are no-ops. Used by
/// both the initial keypress and the repeat-timer NudgeTick handler.
fn apply_guide_nudge(guides: &mut [Guide], idx: usize, dir: NudgeDir, step: i32) -> bool {
    let Some(g) = guides.get_mut(idx) else {
        return false;
    };
    match (dir, g.axis) {
        (NudgeDir::Left, GuideAxis::Vertical) => {
            g.position -= step;
            true
        }
        (NudgeDir::Right, GuideAxis::Vertical) => {
            g.position += step;
            true
        }
        (NudgeDir::Up, GuideAxis::Horizontal) => {
            g.position -= step;
            true
        }
        (NudgeDir::Down, GuideAxis::Horizontal) => {
            g.position += step;
            true
        }
        _ => false,
    }
}

/// Primary monitor pixel dimensions, passed as one value instead of a
/// loose `(screen_w, screen_h)` pair.
#[derive(Debug, Clone, Copy)]
struct ScreenSize {
    w: i32,
    h: i32,
}

/// Read-only borrow of the three persisted measurement collections —
/// held rects, guides, and stuck measurements. Used by the HUD render
/// and pointer hit-test paths that only need to look at this state.
#[derive(Clone, Copy)]
struct MeasurementView<'a> {
    held_rects: &'a [HeldRect],
    guides: &'a [Guide],
    stuck_measurements: &'a [StuckMeasurement],
}

/// Small interaction-state flags that toggle HUD appearance without
/// changing the underlying measurement geometry.
#[derive(Debug, Clone, Copy)]
struct HudFlags {
    color_alternate: bool,
    align_mode: bool,
    alt_held: bool,
    stuck_drag_committed: bool,
}

/// Everything (besides the overlay handle and the live cursor `x`/`y`)
/// that `refresh_hud` reads to build a HUD: the current mode, the
/// frozen capture, the persisted measurements, and the assorted
/// interaction flags.
#[derive(Clone, Copy)]
struct HudScene<'a> {
    mode: &'a InteractionMode,
    frozen_frame: Option<&'a NativeFrame>,
    measurements: MeasurementView<'a>,
    pending_guide: Option<GuideAxis>,
    toast: Option<&'a HudToast>,
    tolerance: u32,
    bias: EdgeBias,
    screen: ScreenSize,
    flags: HudFlags,
    resize_handle: Option<ResizeHandle>,
    context_menu: Option<&'a ContextMenuState>,
}

/// Mutable overlay + capture session state shared by the measure-mode
/// toggle and the external-screenshot path: the interaction mode, the
/// overlay handle, the capture backend, and the optionally-claimed
/// preferences hotkey.
struct MeasureSession<'a> {
    mode: &'a mut InteractionMode,
    overlay: &'a mut vernier_platform::OverlayHandle,
    platform: &'a Arc<dyn Platform>,
    monitor: MonitorId,
    frozen_frame: &'a mut Option<NativeFrame>,
    capture_worker: &'a mut Option<CaptureWorker>,
    prefs_hotkey: &'a mut Option<HotkeyId>,
    prepared_activations: &'a mut PreparedActivationStore,
}

/// Mutable persisted + transient session content cleared by the
/// external-screenshot path: the three measurement collections plus
/// the in-flight selection / pending-guide / toast bookkeeping.
struct SessionContent<'a> {
    held_rects: &'a mut Vec<HeldRect>,
    guides: &'a mut Vec<Guide>,
    stuck_measurements: &'a mut Vec<StuckMeasurement>,
    nudge_selection: &'a mut Option<NudgeSelection>,
    last_selected_guide: &'a mut Option<usize>,
    pending_guide: &'a mut Option<GuideAxis>,
    pending_guide_shift_acked: &'a mut bool,
    active_toast: &'a mut Option<HudToast>,
    toast_until: &'a mut Option<Instant>,
}

/// The drag / resize / menu gating state that decides whether the
/// system theme pointer should be shown over the overlay.
#[derive(Debug, Clone, Copy)]
struct PointerGate {
    pending_guide: Option<GuideAxis>,
    dragging_guide: Option<usize>,
    resizing: Option<ResizeOp>,
    resize_handle: Option<ResizeHandle>,
    menu_open: bool,
    alt_held: bool,
    stuck_drag_committed: bool,
}

/// Identifies one nudge increment: which direction, which held rect,
/// and whether Shift's 10 px multiplier is active.
#[derive(Debug, Clone, Copy)]
struct NudgeStep {
    dir: NudgeDir,
    idx: usize,
    shift_held: bool,
}

/// Read-only HUD render inputs for `apply_nudge_step`. Mirrors the
/// data in `HudScene` but without `held_rects` (the nudge mutates
/// that collection, so it is passed separately and re-borrowed once
/// the move is applied) and adds the live-cursor / toast bookkeeping
/// the nudge path needs to rebuild the scene.
struct NudgeRenderCtx<'a> {
    mode: &'a InteractionMode,
    frozen_frame: Option<&'a NativeFrame>,
    guides: &'a [Guide],
    stuck_measurements: &'a [StuckMeasurement],
    pending_guide: Option<GuideAxis>,
    last_pointer_xy: Option<(f64, f64)>,
    active_toast: &'a Option<HudToast>,
    toast_until: Option<Instant>,
    tolerance: u32,
    bias: EdgeBias,
    screen: ScreenSize,
    flags: HudFlags,
    context_menu: Option<&'a ContextMenuState>,
}

/// The frozen capture plus the edge-detection tolerance — the two
/// inputs the pointer-button path needs to run edge detection and
/// snap-shrink against the captured frame.
#[derive(Clone, Copy)]
struct CaptureFrame<'a> {
    frozen_frame: Option<&'a NativeFrame>,
    tolerance: u32,
    bias: EdgeBias,
}

/// Mutable borrow of the persisted measurement collections plus the
/// sticky nudge selection — the state `handle_pointer_button` edits
/// in place (pushing/removing held rects, clearing the selection).
/// The mutable counterpart of the read-only [`MeasurementView`].
struct MeasurementEdit<'a> {
    guides: &'a mut [Guide],
    stuck_measurements: &'a mut [StuckMeasurement],
    held_rects: &'a mut Vec<HeldRect>,
    nudge_selection: &'a mut Option<NudgeSelection>,
    drawing_start_guide_snap: &'a mut GuidePointSnap,
}

/// Small appearance flags read by the pointer-button path: the
/// alternate color scheme and whether Alt is held (Alt disables guide
/// snapping).
#[derive(Debug, Clone, Copy)]
struct PointerButtonFlags {
    color_alternate: bool,
    alt_held: bool,
}

/// One nudge increment: shift the held rect at `idx` 1 px in the
/// given direction (10 px when Shift is held) and repaint the HUD.
/// Used both for the initial press and for the follow-up
/// `NudgeTick` events the repeat timer sends.
fn apply_nudge_step(
    nudge: NudgeStep,
    held_rects: &mut [HeldRect],
    overlay: &mut vernier_platform::OverlayHandle,
    last_hud_redraw: &mut Instant,
    ctx: &NudgeRenderCtx,
) {
    let NudgeStep {
        dir,
        idx,
        shift_held,
    } = nudge;
    if idx >= held_rects.len() {
        return;
    }
    let step = if shift_held { 10.0 } else { 1.0 };
    let (dx, dy) = match dir {
        NudgeDir::Left => (-step, 0.0),
        NudgeDir::Right => (step, 0.0),
        NudgeDir::Up => (0.0, -step),
        NudgeDir::Down => (0.0, step),
    };
    if let Some(rect) = held_rects.get_mut(idx) {
        rect.rect_start.0 += dx;
        rect.rect_start.1 += dy;
        rect.rect_end.0 += dx;
        rect.rect_end.1 += dy;
    }
    // Rate-limit buffer commits to ~60 Hz. Hyprland disconnects
    // clients that sustain faster commit rates without
    // `wl_surface.frame()` callback backpressure (broken pipe →
    // dead overlay). Position math still applies every tick; only
    // the redraw is throttled.
    if last_hud_redraw.elapsed() < HUD_REDRAW_INTERVAL {
        return;
    }
    if let Some((x, y)) = ctx.last_pointer_xy {
        *last_hud_redraw = Instant::now();
        let toast = current_toast(ctx.active_toast, ctx.toast_until);
        let scene = HudScene {
            mode: ctx.mode,
            frozen_frame: ctx.frozen_frame,
            measurements: MeasurementView {
                held_rects,
                guides: ctx.guides,
                stuck_measurements: ctx.stuck_measurements,
            },
            pending_guide: ctx.pending_guide,
            toast,
            tolerance: ctx.tolerance,
            bias: ctx.bias,
            screen: ctx.screen,
            flags: ctx.flags,
            resize_handle: None,
            context_menu: ctx.context_menu,
        };
        refresh_hud(overlay, &scene, x, y);
    }
}

fn log_shortcut_accels(p: &ParsedShortcuts) {
    use vernier_platform::Modifiers;
    let fmt = |a: &Option<Accelerator>| {
        a.as_ref()
            .map(|x| x.to_string_key())
            .unwrap_or_else(|| "<unset>".into())
    };
    let fmt_mod = |m: &Option<Modifiers>| -> String {
        match m {
            Some(x) if *x == Modifiers::SHIFT => "SHIFT".into(),
            Some(x) if *x == Modifiers::CTRL => "CTRL".into(),
            Some(x) if *x == Modifiers::ALT => "ALT".into(),
            Some(x) if *x == Modifiers::META => "SUPER".into(),
            _ => "<unset>".into(),
        }
    };
    log::info!(
        "shortcuts reloaded — clear_and_hide={} restore={} capture={} crosshair={} \
         guide_h={} guide_v={} color_toggle={} stuck_h={} stuck_v={} \
         refresh={} tol_up={} tol_down={} bias_cycle={} nudge_l={} nudge_r={} nudge_u={} nudge_d={} \
         screenshot={}",
        fmt(&p.clear_and_hide),
        fmt(&p.restore),
        fmt(&p.capture),
        fmt_mod(&p.crosshair),
        fmt(&p.guide_horizontal),
        fmt(&p.guide_vertical),
        fmt(&p.color_toggle),
        fmt(&p.stuck_horizontal),
        fmt(&p.stuck_vertical),
        fmt(&p.refresh_capture),
        fmt(&p.tolerance_up),
        fmt(&p.tolerance_down),
        fmt(&p.bias_cycle),
        fmt(&p.nudge_left),
        fmt(&p.nudge_right),
        fmt(&p.nudge_up),
        fmt(&p.nudge_down),
        fmt(&p.take_normal_screenshot),
    );
}

fn parse_shortcut_accels(s: &Settings) -> ParsedShortcuts {
    ParsedShortcuts {
        clear_and_hide: Accelerator::parse(&s.shortcuts.clear_and_hide),
        clear_and_exit: Accelerator::parse(&s.shortcuts.clear_and_exit),
        restore: Accelerator::parse(&s.shortcuts.restore_session),
        capture: Accelerator::parse(&s.shortcuts.capture),
        crosshair: parse_modifier_only(&s.shortcuts.crosshair_mode),
        guide_horizontal: Accelerator::parse(&s.shortcuts.guide_horizontal),
        guide_vertical: Accelerator::parse(&s.shortcuts.guide_vertical),
        color_toggle: Accelerator::parse(&s.shortcuts.color_toggle),
        stuck_horizontal: Accelerator::parse(&s.shortcuts.stuck_horizontal),
        stuck_vertical: Accelerator::parse(&s.shortcuts.stuck_vertical),
        refresh_capture: Accelerator::parse(&s.shortcuts.refresh_capture),
        tolerance_up: Accelerator::parse(&s.shortcuts.tolerance_up),
        tolerance_down: Accelerator::parse(&s.shortcuts.tolerance_down),
        bias_cycle: Accelerator::parse(&s.shortcuts.bias_cycle),
        nudge_left: Accelerator::parse(&s.shortcuts.nudge_left),
        nudge_right: Accelerator::parse(&s.shortcuts.nudge_right),
        nudge_up: Accelerator::parse(&s.shortcuts.nudge_up),
        nudge_down: Accelerator::parse(&s.shortcuts.nudge_down),
        take_normal_screenshot: Accelerator::parse(&s.shortcuts.take_normal_screenshot),
    }
}

/// Translate the XKB keysym + currently-held modifier state into a
/// platform `Accelerator` so the daemon's keyboard handler can
/// match against `settings.shortcuts.*`. Returns `None` for keys
/// the user can't reasonably bind (lone modifiers, dead keys, …).
fn xkb_to_accelerator(
    keysym: u32,
    shift_held: bool,
    ctrl_held: bool,
    alt_held: bool,
    super_held: bool,
) -> Option<Accelerator> {
    use vernier_platform::{Key, Modifiers};
    let key = match keysym {
        0xff1b => Key::Escape,
        0xff0d | 0xff8d => Key::Enter,
        0xff09 => Key::Tab,
        0xff08 => Key::Backspace,
        0xffff => Key::Delete,
        0x0020 => Key::Space,
        0xff51 => Key::Left,
        0xff52 => Key::Up,
        0xff53 => Key::Right,
        0xff54 => Key::Down,
        // Function keys F1..F12 = 0xffbe..0xffc9
        0xffbe..=0xffc9 => Key::F((keysym - 0xffbe + 1) as u8),
        // Letters: lowercase a-z = 0x0061..0x007a, uppercase A-Z =
        // 0x0041..0x005a. Normalize to lowercase Char — the
        // SHIFT modifier is carried separately so "shift+f" and
        // "F" both round-trip to Key::Char('f') + shift.
        0x0061..=0x007a => Key::Char(char::from_u32(keysym)?),
        0x0041..=0x005a => Key::Char(char::from_u32(keysym + 0x20)?),
        // Digits 0-9 (no modifier).
        0x0030..=0x0039 => Key::Char(char::from_u32(keysym)?),
        // Punctuation that the prefs UI spells out (PLUS / MINUS
        // / EQUAL / UNDERSCORE). Keypad variants normalize to the
        // same Char so a single binding catches both.
        0x002b | 0xffab => Key::Char('+'),
        0x002d | 0xffad => Key::Char('-'),
        0x003d => Key::Char('='),
        0x005f => Key::Char('_'),
        _ => return None,
    };
    let mut modifiers = Modifiers::NONE;
    if shift_held {
        modifiers |= Modifiers::SHIFT;
    }
    if ctrl_held {
        modifiers |= Modifiers::CTRL;
    }
    if alt_held {
        modifiers |= Modifiers::ALT;
    }
    if super_held {
        modifiers |= Modifiers::META;
    }
    // Shifted-only punctuation (`+` and `_` on US layouts) already
    // implies SHIFT in the keysym itself — strip it so the
    // accelerator round-trips with the stored "PLUS" / "UNDERSCORE"
    // (which parse as Char with NO modifier).
    if matches!(key, Key::Char('+') | Key::Char('_')) {
        modifiers = Modifiers(modifiers.0 & !Modifiers::SHIFT.0);
    }
    Some(Accelerator { modifiers, key })
}

/// Spawn `vernier prefs` and return the `Child` handle so the
/// caller can track whether the window is still open. Used by the
/// toggle (tray click) and the open-if-closed (IPC `open-prefs`)
/// paths. Returns `None` if the spawn failed.
fn spawn_prefs_window() -> Option<std::process::Child> {
    let exe = std::env::current_exe().ok();
    let mut cmd = match exe {
        Some(p) => std::process::Command::new(p),
        None => std::process::Command::new("vernier"),
    };
    cmd.arg("prefs");
    match cmd.spawn() {
        Ok(child) => {
            log::info!("prefs window spawned (pid {})", child.id());
            Some(child)
        }
        Err(e) => {
            log::warn!("spawn prefs: {e:#}");
            None
        }
    }
}

/// Tray click semantics: open prefs if not running, close it if
/// running. Closing kills the subprocess (egui shuts down cleanly
/// on SIGKILL — there's no editable state besides the in-memory
/// settings copy, which the user already had a chance to save).
fn toggle_prefs_window(handle: &mut Option<std::process::Child>) {
    if let Some(child) = handle.as_mut() {
        // try_wait returns Ok(None) while the child is still alive.
        if matches!(child.try_wait(), Ok(None)) {
            if let Some(mut c) = handle.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
            log::info!("prefs window closed via tray toggle");
            return;
        }
    }
    // Either no child or it has already exited — replace with a
    // fresh one.
    *handle = spawn_prefs_window();
}

/// Open prefs, or bring the existing window to the front when one is
/// already up. Keeps the `vernier` (no-args) IPC path from spawning a
/// duplicate, and ensures every "Preferences..." invocation (tray
/// menu, in-overlay menu, Cmd+, hotkey) lands the prefs window in
/// front of whatever the user was looking at instead of silently
/// no-op'ing when prefs was already open behind another app.
fn ensure_prefs_window(handle: &mut Option<std::process::Child>) {
    if let Some(child) = handle.as_mut() {
        if matches!(child.try_wait(), Ok(None)) {
            log::info!("prefs window already open — focusing existing window");
            focus_prefs_window(handle.as_ref());
            return;
        }
    }
    *handle = spawn_prefs_window();
}

/// Bring the prefs window to the foreground when it's already open.
/// macOS only: routes through `NSRunningApplication
/// .runningApplicationWithProcessIdentifier(...)
/// .activateWithOptions(...)`, which raises every window owned by
/// the prefs process and gives them focus. On Linux/Windows this is
/// a no-op — eframe / winit handles focus on creation, and the
/// existing "already running, do nothing" branch is fine since
/// users typically expect the existing window to surface via the
/// window manager.
#[allow(unused_variables)]
fn focus_prefs_window(child: Option<&std::process::Child>) {
    #[cfg(target_os = "macos")]
    {
        let Some(pid) = child.map(|c| c.id() as i32) else {
            return;
        };
        vernier_platform::focus_macos_app_by_pid(pid);
    }
}

/// Returns the active toast iff its dismissal time hasn't passed.
fn current_toast(toast: &Option<HudToast>, until: Option<Instant>) -> Option<&HudToast> {
    if until.is_some_and(|t| Instant::now() < t) {
        toast.as_ref()
    } else {
        None
    }
}

/// Spawn a detached thread that sleeps for `delay` and then enqueues
/// `MainEvent::ToastElapsed` so the main loop can dismiss the toast.
fn spawn_toast_timer(
    tx: &std::sync::mpsc::Sender<MainEvent>,
    delay: Duration,
    exit_measurement: bool,
) {
    let tx = tx.clone();
    std::thread::Builder::new()
        .name("vernier-toast-timer".into())
        .spawn(move || {
            std::thread::sleep(delay);
            let _ = tx.send(MainEvent::ToastElapsed { exit_measurement });
        })
        .ok();
}

/// Spawn a detached thread that enqueues `MainEvent::PollDisplays`
/// every 2s. `monitors()` is a cheap lock+clone, so the poll lets the
/// daemon track runtime display scale / resolution changes without a
/// restart.
fn spawn_display_poll(tx: &std::sync::mpsc::Sender<MainEvent>) {
    let tx = tx.clone();
    std::thread::Builder::new()
        .name("vernier-display-poll".into())
        .spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(2));
                if tx.send(MainEvent::PollDisplays).is_err() {
                    break;
                }
            }
        })
        .ok();
}

fn spawn_companion_lease_expiry(tx: &std::sync::mpsc::Sender<MainEvent>, generation: u64) {
    let tx = tx.clone();
    std::thread::Builder::new()
        .name("vernier-companion-lease".into())
        .spawn(move || {
            std::thread::sleep(COMPANION_LEASE_DURATION);
            let _ = tx.send(MainEvent::CompanionLeaseElapsed { generation });
        })
        .ok();
}

fn spawn_prepared_activation_expiry(tx: &std::sync::mpsc::Sender<MainEvent>, token: String) {
    let tx = tx.clone();
    std::thread::Builder::new()
        .name("vernier-prepared-activation-expiry".into())
        .spawn(move || {
            std::thread::sleep(PREPARED_ACTIVATION_TTL);
            let _ = tx.send(MainEvent::PreparedActivationElapsed { token });
        })
        .ok();
}

#[derive(Debug)]
enum MainEvent {
    Platform(PlatformEvent),
    Ipc(IpcCmd),
    /// Internal: a transient on-screen toast (tolerance feedback or
    /// post-screenshot confirmation) has elapsed and should be cleared.
    /// `exit_measurement` is true for the screenshot toast — the
    /// overlay closes after the toast fades.
    ToastElapsed {
        exit_measurement: bool,
    },
    /// Internal: nudge auto-repeat tick. Fired by a worker thread
    /// while the user holds a nudge key — SCTK's software repeat
    /// wasn't reliably scheduling on Hyprland, so we drive our
    /// own timer with a generation counter for cancellation.
    NudgeTick {
        dir: NudgeDir,
        generation: u64,
    },
    /// Internal: 2s periodic poll so the daemon notices monitor scale
    /// / resolution changes instead of running on stale geometry.
    PollDisplays,
    /// The timeout for a particular shell-companion heartbeat. Only
    /// the current lease generation is allowed to restore the tray.
    CompanionLeaseElapsed {
        generation: u64,
    },
    /// Hard lifetime bound for a popup-free frame pinned by the shell
    /// companion. The token makes expiry latest-wins just like the lease.
    PreparedActivationElapsed {
        token: String,
    },
}

#[derive(Debug, Clone, Copy)]
enum ButtonOutcome {
    None,
    /// User clicked the camera pill on a held rect. The handler
    /// itself can't safely capture: in live (`freeze_screen = false`)
    /// mode the most recent PipeWire frame includes Vernier's own
    /// HUD (camera icon, custom crosshair), so cropping it directly
    /// bakes those decorations into the saved PNG. The caller does
    /// the clean-capture dance: blank the HUD, wait for a fresh
    /// PipeWire frame, capture, save, restore.
    ScreenshotPillClicked {
        rs: Px,
        re: Px,
    },
}

/// Result of [`take_held_screenshot`]. Propagated through
/// [`ButtonOutcome::ScreenshotTaken`] so the main loop knows
/// whether to clear-and-hide (handoff: user has moved on to the
/// external annotation app) or stay in measure mode for follow-up
/// shots (local save: file already on disk, nothing else to do).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureOutcome {
    /// The image was written to `output_dir` (or printed) and
    /// vernier retains control.
    SavedLocal,
    /// The image was written to a temp PNG and spawned in the
    /// configured handoff app. Vernier should get out of the
    /// way.
    HandedOff,
}

#[derive(Debug)]
enum IpcCmd {
    Toggle,
    Activate,
    Deactivate,
    Status {
        reply: SyncSender<String>,
    },
    Clear {
        reply: SyncSender<String>,
    },
    CompanionAttach {
        reply: SyncSender<()>,
    },
    CompanionPrepareActivate {
        reply: SyncSender<String>,
    },
    CompanionActivate {
        token: String,
        reply: SyncSender<String>,
    },
    CompanionCancelActivate {
        token: String,
        reply: SyncSender<String>,
    },
    Quit,
    Capture(PathBuf),
    DetectEdges {
        x: i32,
        y: i32,
        tolerance: u32,
        /// Per-call bias override; `None` = use the daemon's
        /// configured `edge_bias`.
        bias: Option<EdgeBias>,
        reply: SyncSender<String>,
    },
    /// Re-read settings.toml and apply user-tunable behavior
    /// (default tolerance, foreground colors, screenshot dir, …).
    /// Sent by the prefs window after each save.
    ReloadSettings,
    /// Spawn `vernier prefs` so the tray menu can open the
    /// settings UI without the daemon embedding it.
    OpenPrefs,
}

fn ipc_loop(
    listener: std::os::unix::net::UnixListener,
    sender: std::sync::mpsc::Sender<MainEvent>,
) {
    use std::io::{BufRead, BufReader, Write};
    for incoming in listener.incoming() {
        let stream = match incoming {
            Ok(s) => s,
            Err(e) => {
                log::warn!("ipc accept: {e}");
                continue;
            }
        };
        let mut writer = match stream.try_clone() {
            Ok(w) => w,
            Err(e) => {
                log::warn!("ipc clone: {e}");
                continue;
            }
        };
        let reader = BufReader::new(stream);
        for line in reader.lines() {
            let Ok(line) = line else { break };
            let trimmed = line.trim();
            let (cmd, arg) = trimmed.split_once(' ').unwrap_or((trimmed, ""));
            match cmd {
                "toggle" => {
                    if sender.send(MainEvent::Ipc(IpcCmd::Toggle)).is_err() {
                        return;
                    }
                }
                "activate" => {
                    if sender.send(MainEvent::Ipc(IpcCmd::Activate)).is_err() {
                        return;
                    }
                }
                "deactivate" => {
                    if sender.send(MainEvent::Ipc(IpcCmd::Deactivate)).is_err() {
                        return;
                    }
                }
                "status" => {
                    let (tx, rx) = std::sync::mpsc::sync_channel::<String>(1);
                    if sender
                        .send(MainEvent::Ipc(IpcCmd::Status { reply: tx }))
                        .is_err()
                    {
                        return;
                    }
                    match rx.recv_timeout(Duration::from_secs(2)) {
                        Ok(resp) => {
                            let _ = writer.write_all(resp.as_bytes());
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            let _ = writer.write_all(b"error: daemon status timed out\n");
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                            let _ = writer.write_all(b"error: daemon dropped status reply\n");
                        }
                    }
                }
                "clear" => {
                    let (tx, rx) = std::sync::mpsc::sync_channel::<String>(1);
                    if sender
                        .send(MainEvent::Ipc(IpcCmd::Clear { reply: tx }))
                        .is_err()
                    {
                        return;
                    }
                    match rx.recv_timeout(Duration::from_secs(2)) {
                        Ok(response) => {
                            let _ = writer.write_all(response.as_bytes());
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            let _ = writer.write_all(b"error: clear request timed out\n");
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                            let _ = writer.write_all(b"error: daemon dropped clear reply\n");
                        }
                    }
                }
                "companion" => {
                    let parts: Vec<&str> = arg.split_whitespace().collect();
                    if parts.as_slice() == ["attach"] {
                        let (tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
                        if sender
                            .send(MainEvent::Ipc(IpcCmd::CompanionAttach { reply: tx }))
                            .is_err()
                        {
                            return;
                        }
                        match rx.recv_timeout(Duration::from_secs(2)) {
                            Ok(()) => {
                                let _ = writer.write_all(b"ok\n");
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                                let _ = writer.write_all(b"error: companion attach timed out\n");
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                                let _ =
                                    writer.write_all(b"error: daemon dropped companion reply\n");
                            }
                        }
                        continue;
                    }

                    let (tx, rx) = std::sync::mpsc::sync_channel::<String>(1);
                    let ipc = match parts.as_slice() {
                        ["prepare-activate"] => IpcCmd::CompanionPrepareActivate { reply: tx },
                        ["activate", token] => IpcCmd::CompanionActivate {
                            token: (*token).to_owned(),
                            reply: tx,
                        },
                        ["cancel-activate", token] => IpcCmd::CompanionCancelActivate {
                            token: (*token).to_owned(),
                            reply: tx,
                        },
                        _ => {
                            let _ = writer.write_all(
                                b"error: companion attach|prepare-activate|activate TOKEN|cancel-activate TOKEN\n",
                            );
                            continue;
                        }
                    };
                    if sender.send(MainEvent::Ipc(ipc)).is_err() {
                        return;
                    }
                    match rx.recv_timeout(Duration::from_secs(5)) {
                        Ok(response) => {
                            let _ = writer.write_all(response.as_bytes());
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            let _ = writer.write_all(b"error: companion request timed out\n");
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                            let _ = writer.write_all(b"error: daemon dropped companion reply\n");
                        }
                    }
                }
                "quit" => {
                    if sender.send(MainEvent::Ipc(IpcCmd::Quit)).is_err() {
                        return;
                    }
                }
                "capture" if !arg.is_empty() => {
                    if sender
                        .send(MainEvent::Ipc(IpcCmd::Capture(PathBuf::from(arg))))
                        .is_err()
                    {
                        return;
                    }
                }
                "detect-edges" => {
                    let parts: Vec<&str> = arg.split_whitespace().collect();
                    let x = parts.first().and_then(|s| s.parse::<i32>().ok());
                    let y = parts.get(1).and_then(|s| s.parse::<i32>().ok());
                    let tol = parts
                        .get(2)
                        .and_then(|s| s.parse::<u32>().ok())
                        .unwrap_or(30);
                    let bias = parts
                        .get(3)
                        .and_then(|s| match s.to_ascii_lowercase().as_str() {
                            "inner" => Some(EdgeBias::Inner),
                            "midpoint" | "mid" => Some(EdgeBias::Midpoint),
                            "outer" => Some(EdgeBias::Outer),
                            _ => None,
                        });
                    let (Some(x), Some(y)) = (x, y) else {
                        let _ = writer.write_all(b"error: detect-edges X Y [tolerance] [bias]\n");
                        continue;
                    };
                    let (tx, rx) = std::sync::mpsc::sync_channel::<String>(1);
                    if sender
                        .send(MainEvent::Ipc(IpcCmd::DetectEdges {
                            x,
                            y,
                            tolerance: tol,
                            bias,
                            reply: tx,
                        }))
                        .is_err()
                    {
                        return;
                    }
                    match rx.recv() {
                        Ok(resp) => {
                            let _ = writer.write_all(resp.as_bytes());
                        }
                        Err(_) => {
                            let _ = writer.write_all(b"error: daemon dropped reply\n");
                        }
                    }
                }
                "reload-settings" => {
                    if sender.send(MainEvent::Ipc(IpcCmd::ReloadSettings)).is_err() {
                        return;
                    }
                }
                "open-prefs" => {
                    if sender.send(MainEvent::Ipc(IpcCmd::OpenPrefs)).is_err() {
                        return;
                    }
                }
                "version" => {
                    // Answered directly here — no main-loop roundtrip
                    // needed since the build_id is a process-lifetime
                    // constant captured at daemon startup.
                    let _ = writer.write_all(format!("{}\n", vernier_core::build_id()).as_bytes());
                }
                "figma-status" => {
                    // Preferences runs as a separate process, so it
                    // cannot read the daemon's process-local active
                    // zoom lease directly. Answer from this IPC thread.
                    let status = if vernier_platform::figma_bridge::current_figma_zoom().is_some() {
                        b"active\n".as_slice()
                    } else {
                        b"inactive\n".as_slice()
                    };
                    let _ = writer.write_all(status);
                }
                #[cfg(target_os = "linux")]
                "capture-chord" => {
                    // Read raw key events via evdev so the prefs UI
                    // can record SUPER-containing chords — egui-winit
                    // drops Super in its Linux Modifiers translation.
                    //
                    // Spawn a worker thread for the long-running
                    // record_chord call so ipc_loop keeps accepting
                    // new connections; otherwise the prefs window's
                    // ~750 ms daemon-alive probe would block on
                    // connect for the duration of the 30 s capture
                    // window, freezing the UI thread → ANR.
                    //
                    // Break out of the per-connection line loop too:
                    // we've handed the writer to the worker, so this
                    // connection is done from ipc_loop's perspective.
                    use vernier_platform::linux::chord_capture::{
                        DEFAULT_RECORD_TIMEOUT, RecordError, record_chord,
                    };
                    let mut worker_writer = match writer.try_clone() {
                        Ok(w) => w,
                        Err(e) => {
                            log::warn!("capture-chord clone: {e}");
                            let _ = writer.write_all(b"error: ipc clone failed\n");
                            continue;
                        }
                    };
                    std::thread::spawn(move || {
                        log::info!("capture-chord: worker entering record_chord");
                        let result = record_chord(DEFAULT_RECORD_TIMEOUT);
                        let reply = match &result {
                            Ok(chord) => {
                                log::info!("capture-chord: got chord {chord:?}");
                                format!("{chord}\n")
                            }
                            Err(RecordError::Timeout) => {
                                log::info!("capture-chord: timeout");
                                "cancel\n".to_string()
                            }
                            Err(e) => {
                                log::warn!("capture-chord: error {e}");
                                format!("error: {e}\n")
                            }
                        };
                        match worker_writer.write_all(reply.as_bytes()) {
                            Ok(()) => log::info!("capture-chord: reply sent"),
                            Err(e) => log::warn!("capture-chord: write reply failed: {e}"),
                        }
                    });
                    break;
                }
                other => {
                    log::debug!("ipc unknown command: {other:?}");
                    let _ =
                        writer.write_all(format!("error: unknown command: {other}\n").as_bytes());
                }
            }
        }
    }
}

/// Linux input event code for the left mouse button (BTN_LEFT).
const BTN_LEFT: u32 = 0x110;
/// Linux input event code for the right mouse button (BTN_RIGHT).
const BTN_RIGHT: u32 = 0x111;

/// Width of the right-click context menu in logical pixels. Hard-coded
/// (rather than auto-fit) so the renderer and the main-loop hit-tester
/// stay in sync without sharing fontdue measurements across crates.
/// Sized to comfortably fit the longest label ("Hold Horizontal
/// Distance") + its shortcut hint with generous padding.
const MENU_WIDTH_LOGICAL: f64 = 340.0;

/// In-flight state of the right-click context menu.
#[derive(Clone, Copy, Debug)]
struct ContextMenuState {
    /// Top-left in logical pixels, already clamped at open-time so the
    /// menu fits on-screen.
    origin: (f64, f64),
    /// Cursor position at the moment the menu opened. While the menu
    /// is open, the live measurement crosshair / edge detection
    /// freezes here so the readout doesn't track the mouse as the
    /// user navigates rows.
    cursor_at_open: (f64, f64),
    hovered: Option<usize>,
}

#[derive(Clone, Copy, Debug)]
enum MenuAction {
    AddHorizontalGuide,
    AddVerticalGuide,
    HoldHorizontalDistance,
    HoldVerticalDistance,
    OpenScreenshotTool,
    EnterBackgroundMode,
    RestoreLastSession,
    OpenPrefs,
    ClearAll,
    CloseVernier,
}

struct MenuItemDef {
    label: &'static str,
    /// Which live preference supplies this row's shortcut hint.
    /// The renderer resolves it from the daemon's current settings
    /// every time the menu is drawn, so rebinding in Preferences
    /// cannot leave a stale label here.
    shortcut: Option<MenuShortcut>,
    icon: HudContextMenuIcon,
    action: MenuAction,
    divider_after: bool,
}

#[derive(Clone, Copy, Debug)]
enum MenuShortcut {
    Toggle,
    RestoreSession,
    GuideHorizontal,
    GuideVertical,
    StuckHorizontal,
    StuckVertical,
    TakeNormalScreenshot,
}

impl MenuShortcut {
    fn configured_value(self, shortcuts: &ShortcutSettings) -> &str {
        match self {
            Self::Toggle => &shortcuts.toggle,
            Self::RestoreSession => &shortcuts.restore_session,
            Self::GuideHorizontal => &shortcuts.guide_horizontal,
            Self::GuideVertical => &shortcuts.guide_vertical,
            Self::StuckHorizontal => &shortcuts.stuck_horizontal,
            Self::StuckVertical => &shortcuts.stuck_vertical,
            Self::TakeNormalScreenshot => &shortcuts.take_normal_screenshot,
        }
    }
}

const MENU_ITEMS: &[MenuItemDef] = &[
    MenuItemDef {
        label: "Add Horizontal Guide",
        shortcut: Some(MenuShortcut::GuideHorizontal),
        icon: HudContextMenuIcon::GuideH,
        action: MenuAction::AddHorizontalGuide,
        divider_after: false,
    },
    MenuItemDef {
        label: "Add Vertical Guide",
        shortcut: Some(MenuShortcut::GuideVertical),
        icon: HudContextMenuIcon::GuideV,
        action: MenuAction::AddVerticalGuide,
        divider_after: true,
    },
    MenuItemDef {
        label: "Hold Horizontal Distance",
        shortcut: Some(MenuShortcut::StuckHorizontal),
        icon: HudContextMenuIcon::StuckH,
        action: MenuAction::HoldHorizontalDistance,
        divider_after: false,
    },
    MenuItemDef {
        label: "Hold Vertical Distance",
        shortcut: Some(MenuShortcut::StuckVertical),
        icon: HudContextMenuIcon::StuckV,
        action: MenuAction::HoldVerticalDistance,
        divider_after: true,
    },
    MenuItemDef {
        label: "Take Normal Screenshot",
        shortcut: Some(MenuShortcut::TakeNormalScreenshot),
        icon: HudContextMenuIcon::Camera,
        action: MenuAction::OpenScreenshotTool,
        divider_after: false,
    },
    MenuItemDef {
        label: "Enter Background Mode",
        shortcut: Some(MenuShortcut::Toggle),
        icon: HudContextMenuIcon::Background,
        action: MenuAction::EnterBackgroundMode,
        divider_after: false,
    },
    MenuItemDef {
        label: "Restore Last Session",
        shortcut: Some(MenuShortcut::RestoreSession),
        icon: HudContextMenuIcon::Restore,
        action: MenuAction::RestoreLastSession,
        divider_after: true,
    },
    MenuItemDef {
        // Shortcut hint is intentionally None — the actual binding
        // is Cmd+, on macOS and Ctrl+, elsewhere, and is not a user
        // preference. The keyboard shortcut still works while the
        // overlay is active.
        label: "Preferences…",
        shortcut: None,
        icon: HudContextMenuIcon::Settings,
        action: MenuAction::OpenPrefs,
        divider_after: true,
    },
    MenuItemDef {
        label: "Clear All",
        shortcut: None,
        icon: HudContextMenuIcon::Clear,
        action: MenuAction::ClearAll,
        divider_after: false,
    },
    MenuItemDef {
        label: "Close Vernier",
        shortcut: None,
        icon: HudContextMenuIcon::Close,
        action: MenuAction::CloseVernier,
        divider_after: false,
    },
];

/// Layout constants shared with `draw_context_menu` in the renderer.
/// Keep these in sync — they're the source of truth for both the
/// hit-test here and the visual layout in wayland.rs.
const MENU_ROW_H: f64 = 32.0;
const MENU_PAD_Y: f64 = 10.0;
const MENU_DIV_PAD_V: f64 = 8.0;
const MENU_DIV_HEIGHT: f64 = 1.0;

/// Total height of the menu in logical px — pad + rows + dividers.
/// Identical formula to the renderer's so clamping stays in sync.
fn menu_content_height_logical(items: &[MenuItemDef]) -> f64 {
    let mut h = MENU_PAD_Y * 2.0;
    for (i, it) in items.iter().enumerate() {
        h += MENU_ROW_H;
        if it.divider_after && i + 1 < items.len() {
            h += 2.0 * MENU_DIV_PAD_V + MENU_DIV_HEIGHT;
        }
    }
    h
}

/// Hit-test the cursor against the menu. Returns the row index under
/// the cursor, or `None` if the cursor is on a divider gap or outside
/// the menu bounds.
fn menu_hit_row(origin: (f64, f64), items: &[MenuItemDef], cursor: (f64, f64)) -> Option<usize> {
    let cx = cursor.0 - origin.0;
    let cy = cursor.1 - origin.1;
    if !(0.0..MENU_WIDTH_LOGICAL).contains(&cx) {
        return None;
    }
    let mut row_y = MENU_PAD_Y;
    for (i, it) in items.iter().enumerate() {
        if cy >= row_y && cy < row_y + MENU_ROW_H {
            return Some(i);
        }
        row_y += MENU_ROW_H;
        if it.divider_after && i + 1 < items.len() {
            row_y += 2.0 * MENU_DIV_PAD_V + MENU_DIV_HEIGHT;
        }
    }
    None
}

/// Cursor inside the menu's outer bounding box (used to decide whether
/// a left-click means "click outside → close" or "click on a row").
fn menu_contains(origin: (f64, f64), items: &[MenuItemDef], cursor: (f64, f64)) -> bool {
    let cx = cursor.0 - origin.0;
    let cy = cursor.1 - origin.1;
    (0.0..MENU_WIDTH_LOGICAL).contains(&cx) && cy >= 0.0 && cy < menu_content_height_logical(items)
}

/// Convert the static items table to the renderer-friendly form.
/// Capture the held rect using `grim` (wlr-screencopy). PipeWire's
/// frames include the OS cursor on Hyprland regardless of the
/// portal's `CursorMode::Hidden` setting; grim reads the surface
/// buffer directly, which excludes the cursor by default. Vernier's
/// own overlay is hidden by the caller (overlay.set_hud(None) + a
/// brief wait) before this fires, so grim sees a clean desktop too.
#[cfg(not(target_os = "macos"))]
fn take_held_screenshot_via_grim(rect_start: Px, rect_end: Px) -> Result<CaptureOutcome> {
    let s = current_settings();
    let prefs = s.screenshots.clone();
    let pad = prefs.padding_px as i32;
    let lo_x = rect_start.x.min(rect_end.x) - pad;
    let lo_y = rect_start.y.min(rect_end.y) - pad;
    let hi_x = rect_start.x.max(rect_end.x) + pad;
    let hi_y = rect_start.y.max(rect_end.y) + pad;
    let w = hi_x - lo_x;
    let h = hi_y - lo_y;
    if w <= 0 || h <= 0 {
        anyhow::bail!("empty screenshot region");
    }
    let region = format!("{},{} {}x{}", lo_x, lo_y, w, h);
    let tmp_path = std::env::temp_dir().join(format!("vernier-grim-{}.png", current_timestamp()));
    let mut cmd = std::process::Command::new("grim");
    cmd.args(["-g", &region]);
    // grim -s downscales the output by the given factor. retina_downscale
    // wants the PNG at logical px rather than the raw HiDPI buffer.
    if prefs.retina_downscale {
        cmd.args(["-s", "1"]);
    }
    cmd.arg(&tmp_path);
    let status = cmd
        .status()
        .with_context(|| "grim spawn failed (is grim installed?)")?;
    if !status.success() {
        anyhow::bail!("grim exited with status {status}");
    }
    let img = image::open(&tmp_path)
        .with_context(|| format!("decode grim output {}", tmp_path.display()))?
        .to_rgba8();
    finish_held_screenshot(img, None, &prefs)
}

/// macOS counterpart to [`take_held_screenshot_via_grim`]: shells out
/// to `/usr/sbin/screencapture` (always installed) for the actual
/// pixel grab, then funnels the decoded PNG through the shared
/// `finish_held_screenshot` post-pipeline so handoff / save / sound
/// behavior matches Linux.
///
/// `screencapture -R x,y,w,h` captures a screen-space region in
/// display *points* (logical px) — the same coordinate space Vernier
/// already uses for `Px` — origin top-left of primary display.
/// `-x` suppresses the system shutter sound (Vernier plays its own
/// when `capture_sound` is on). `-t png` forces PNG output regardless
/// of filename heuristics. The captured frame omits the cursor
/// (screencapture's default for region mode), matching the no-cursor
/// behavior of the Wayland grim path.
///
/// Note: `screencapture` always writes the image at the source
/// display's native pixel resolution (i.e., HiDPI / "retina"); the
/// `retina_downscale` preference is currently honored only on Linux.
/// Add post-decode resizing here when wiring it up on macOS.
#[cfg(target_os = "macos")]
fn take_held_screenshot_via_screencapture(rect_start: Px, rect_end: Px) -> Result<CaptureOutcome> {
    let s = current_settings();
    let prefs = s.screenshots.clone();
    let pad = prefs.padding_px as i32;
    let lo_x = rect_start.x.min(rect_end.x) - pad;
    let lo_y = rect_start.y.min(rect_end.y) - pad;
    let hi_x = rect_start.x.max(rect_end.x) + pad;
    let hi_y = rect_start.y.max(rect_end.y) + pad;
    let w = hi_x - lo_x;
    let h = hi_y - lo_y;
    if w <= 0 || h <= 0 {
        anyhow::bail!("empty screenshot region");
    }
    let region = format!("{},{},{},{}", lo_x, lo_y, w, h);
    let tmp_path =
        std::env::temp_dir().join(format!("vernier-screencapture-{}.png", current_timestamp()));
    let status = std::process::Command::new("/usr/sbin/screencapture")
        .args(["-R", &region, "-x", "-t", "png"])
        .arg(&tmp_path)
        .status()
        .with_context(|| "screencapture spawn failed")?;
    if !status.success() {
        anyhow::bail!("screencapture exited with status {status}");
    }
    // `screencapture` writes the capture at the display's native
    // pixel density (2x on Retina) but tags the PNG with DPI=72,
    // which causes DPI-aware viewers (CleanShot X, Preview, Quick
    // Look, Safari) to render it at the doubled pixel grid — so the
    // image visually appears 2x larger than the region the user
    // measured.
    //
    // Always rewrite the PNG's `pHYs` chunk to advertise the
    // display's actual DPI (typically 144 on Retina). DPI-aware
    // viewers then render the 2x physical-px frame at half size:
    // same logical dimensions as the captured region, every pixel
    // of detail preserved. This is strictly better than downscaling
    // (which would lose detail through interpolation), so we apply
    // it unconditionally on macOS — the prefs `retina_downscale`
    // toggle still gates the Linux-side `grim -s 1` downscale where
    // the pHYs trick doesn't help (annotation tools like Satty
    // ignore PNG DPI metadata).
    //
    // Scale factor is computed from the ratio of captured pixels to
    // requested logical px so a 1x external display gets DPI=72
    // (no rewrite), a 2x Retina gets 144, a hypothetical 3x gets
    // 216 — never wrong even when displays mix.
    let captured_dims = image::image_dimensions(&tmp_path)
        .with_context(|| format!("read dims {}", tmp_path.display()))?;
    let scale_x = captured_dims.0 as f64 / w as f64;
    let dpi = (72.0 * scale_x).round() as i64;
    if dpi != 72 {
        let dpi_str = dpi.to_string();
        let dpi_status = std::process::Command::new("/usr/bin/sips")
            .args(["-s", "dpiWidth", &dpi_str, "-s", "dpiHeight", &dpi_str])
            .arg(&tmp_path)
            .arg("--out")
            .arg(&tmp_path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .with_context(|| "sips spawn failed")?;
        if !dpi_status.success() {
            anyhow::bail!("sips exited with status {dpi_status}");
        }
    }
    let img = image::open(&tmp_path)
        .with_context(|| format!("decode screencapture output {}", tmp_path.display()))?
        .to_rgba8();
    // Pass the source PNG so the handoff / save-to-disk path copies
    // it byte-for-byte instead of going through `image::save`, which
    // would strip the DPI metadata we just wrote.
    finish_held_screenshot(img, Some(&tmp_path), &prefs)
}

/// Post-capture pipeline: shutter sound, handoff to external editor
/// (Satty etc.) OR save to disk + clipboard + notification. Shared
/// between the PipeWire-frame path (legacy, currently unused for
/// the camera-pill click but still wired for tests) and the
/// grim-based path.
///
/// `source_png`, when provided, is the path of a fully-encoded PNG
/// on disk that should be copied (not re-encoded) for any output
/// file. Used on macOS where `screencapture`'s native PNG carries a
/// `pHYs` DPI=144 chunk that we *don't* want `image::save` to strip
/// — DPI-aware viewers (CleanShot X, Preview) use that chunk to
/// render the 2x physical-px frame at logical (point) size, so the
/// captured pixels appear sharp at their measurement dimensions
/// instead of either lossy (downscaled) or doubled (raw).
fn finish_held_screenshot(
    img: image::RgbaImage,
    source_png: Option<&Path>,
    prefs: &vernier_core::ScreenshotSettings,
) -> Result<CaptureOutcome> {
    let final_w = img.width();
    let final_h = img.height();
    if prefs.capture_sound {
        play_shutter_sound();
    }
    if prefs.handoff_enabled && !prefs.handoff_command.is_empty() {
        let app_label = if !prefs.handoff_app_name.is_empty() {
            prefs.handoff_app_name.clone()
        } else {
            prefs.handoff_command.clone()
        };
        let args_template = if prefs.handoff_args.is_empty() {
            "{file}".to_string()
        } else {
            prefs.handoff_args.clone()
        };
        let cmd = prefs.handoff_command.clone();
        let temp_path =
            std::env::temp_dir().join(format!("vernier-handoff-{}.png", current_timestamp()));
        if let Some(src) = source_png {
            std::fs::copy(src, &temp_path)
                .with_context(|| format!("copy {} → {}", src.display(), temp_path.display()))?;
        } else {
            img.save(&temp_path)
                .with_context(|| format!("write {}", temp_path.display()))?;
        }
        let path_str = temp_path.to_string_lossy().into_owned();
        let argv = vernier_core::render_args(&args_template, &path_str);
        let spawned = std::process::Command::new(&cmd).args(&argv).spawn();
        match spawned {
            Ok(_) => {
                log::info!(
                    "screenshot handed off to {}: {} ({}×{})",
                    app_label,
                    path_str,
                    final_w,
                    final_h
                );
                return Ok(CaptureOutcome::HandedOff);
            }
            Err(e) => {
                log::warn!(
                    "handoff spawn failed (cmd={cmd:?}, file={path_str}): {e:#} — \
                     temp file kept for inspection"
                );
                return Ok(CaptureOutcome::SavedLocal);
            }
        }
    }
    let dir = prefs
        .output_dir
        .clone()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(pictures_dir);
    let dir = expand_user_path(&dir);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let timestamp = current_timestamp();
    let template = if prefs.filename_template.trim().is_empty() {
        "screenshot-{ts}.png".to_string()
    } else {
        prefs.filename_template.clone()
    };
    let filename = template
        .replace("{ts}", &timestamp)
        .replace("{w}", &final_w.to_string())
        .replace("{h}", &final_h.to_string());
    let path = dir.join(filename);
    if let Some(src) = source_png {
        std::fs::copy(src, &path)
            .with_context(|| format!("copy {} → {}", src.display(), path.display()))?;
    } else {
        img.save(&path)
            .with_context(|| format!("write {}", path.display()))?;
    }
    log::info!(
        "screenshot saved: {} ({}×{}) padding={} retina_downscale={}",
        path.display(),
        final_w,
        final_h,
        prefs.padding_px,
        prefs.retina_downscale,
    );
    if prefs.copy_to_clipboard {
        if let Ok(file) = std::fs::File::open(&path) {
            let _ = std::process::Command::new("wl-copy")
                .args(["-t", "image/png"])
                .stdin(file)
                .spawn();
        }
    }
    let path_str = path.to_string_lossy().into_owned();
    // Resolve the handoff app once, on the daemon thread, so the
    // notification thread closure owns simple Strings — no Settings
    // borrow held across the notify-send wait. Only fires when both
    // edit_action is on AND the user actually picked an app.
    let handoff_for_action = if prefs.handoff_edit_action && !prefs.handoff_command.is_empty() {
        let label = if !prefs.handoff_app_name.is_empty() {
            prefs.handoff_app_name.clone()
        } else {
            prefs.handoff_command.clone()
        };
        let args = if prefs.handoff_args.is_empty() {
            "{file}".to_string()
        } else {
            prefs.handoff_args.clone()
        };
        Some((prefs.handoff_command.clone(), args, label))
    } else {
        None
    };
    std::thread::spawn(move || {
        let edit_label;
        let mut args: Vec<&str> = vec!["-i", &path_str, "-t", "10000", "Screenshot saved"];
        if let Some((_, _, ref name)) = handoff_for_action {
            edit_label = format!("Click to edit with {name}");
            args.insert(0, "default=Edit");
            args.insert(0, "-A");
            args.push(&edit_label);
        } else {
            args.push(&path_str);
        }
        let result = std::process::Command::new("notify-send")
            .args(&args)
            .output();
        let Some((cmd, args_template, _)) = handoff_for_action else {
            return;
        };
        if let Ok(out) = result {
            let action = String::from_utf8_lossy(&out.stdout);
            if action.trim() == "default" {
                let argv = vernier_core::render_args(&args_template, &path_str);
                let _ = std::process::Command::new(&cmd).args(&argv).spawn();
            }
        }
    });
    Ok(CaptureOutcome::SavedLocal)
}

/// Shared body for the "Take Normal Screenshot" action — fires from
/// both the right-click menu and the `CTRL+S` shortcut. Runs the
/// same teardown as Esc clear-and-hide, then spawns the user's
/// `external_screenshot_command` detached on a 250ms timer (so the
/// overlay-hide commit lands first) and a watchdog that SIGKILLs
/// `hyprpicker` once `slurp` closes.
fn do_take_normal_screenshot(
    session: &mut MeasureSession,
    content: &mut SessionContent,
    color_alternate: bool,
    prefs_accel: Option<Accelerator>,
) {
    let cmd = current_settings()
        .screenshots
        .external_screenshot_command
        .clone();
    log::info!("external screenshot: running clear-and-hide, then spawning {cmd:?}");
    if let Err(e) = save_session(
        content.held_rects,
        content.guides,
        content.stuck_measurements,
    ) {
        log::warn!("save session: {e:#}");
    }
    content.held_rects.clear();
    *content.nudge_selection = None;
    *content.last_selected_guide = None;
    content.guides.clear();
    content.stuck_measurements.clear();
    *content.pending_guide = None;
    *content.pending_guide_shift_acked = false;
    *content.active_toast = None;
    *content.toast_until = None;
    toggle_measurement(
        session,
        MeasurementView {
            held_rects: content.held_rects,
            guides: content.guides,
            stuck_measurements: content.stuck_measurements,
        },
        color_alternate,
        prefs_accel,
    );
    std::thread::sleep(std::time::Duration::from_millis(250));
    let _ = std::process::Command::new("setsid")
        .arg("sh")
        .arg("-c")
        .arg(&cmd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    let watchdog = r#"
for _ in $(seq 1 100); do
  pgrep -x slurp >/dev/null 2>&1 && break
  sleep 0.05
done
while pgrep -x slurp >/dev/null 2>&1; do
  sleep 0.02
done
pkill -KILL -x hyprpicker 2>/dev/null
"#;
    let _ = std::process::Command::new("setsid")
        .arg("sh")
        .arg("-c")
        .arg(watchdog)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

fn build_hud_menu_items() -> Vec<HudContextMenuItem> {
    let shortcuts = current_settings().shortcuts;
    build_hud_menu_items_from_settings(&shortcuts, super_glyph_for_menu())
}

fn build_hud_menu_items_from_settings(
    shortcuts: &ShortcutSettings,
    super_glyph: &str,
) -> Vec<HudContextMenuItem> {
    MENU_ITEMS
        .iter()
        .map(|it| HudContextMenuItem {
            label: it.label.into(),
            shortcut: it.shortcut.and_then(|shortcut| {
                format_menu_shortcut(shortcut.configured_value(shortcuts), super_glyph)
            }),
            icon: it.icon,
            divider_after: it.divider_after,
        })
        .collect()
}

/// Canonicalize one configured accelerator for status/menu consumers.
/// Empty or invalid settings return `None`, because they have no active
/// binding and must not be advertised by either UI.
fn canonical_configured_shortcut(stored: &str) -> Option<String> {
    Accelerator::parse(stored).map(|accelerator| accelerator.to_string_key())
}

/// Render a configured accelerator using compact platform-appropriate glyphs.
fn format_menu_shortcut(stored: &str, super_glyph: &str) -> Option<String> {
    let canonical = canonical_configured_shortcut(stored)?;
    Some(
        canonical
            .split('+')
            .map(|token| match token {
                "CTRL" => "\u{2303}",  // ⌃
                "SHIFT" => "\u{21E7}", // ⇧
                "ALT" => "\u{2325}",   // ⌥
                "SUPER" => super_glyph,
                "ENTER" => "\u{21B5}",     // ↵
                "ESC" => "\u{238B}",       // ⎋
                "TAB" => "\u{21E5}",       // ⇥
                "BACKSPACE" => "\u{232B}", // ⌫
                "DELETE" => "\u{2326}",    // ⌦
                "UP" => "\u{2191}",        // ↑
                "DOWN" => "\u{2193}",      // ↓
                "LEFT" => "\u{2190}",      // ←
                "RIGHT" => "\u{2192}",     // →
                "SPACE" => "\u{2423}",     // ␣
                "PLUS" => "+",
                "MINUS" => "-",
                "EQUAL" => "=",
                "UNDERSCORE" => "_",
                other => other,
            })
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// Glyph (or short text) used for the SUPER / META / "command" key in
/// context-menu shortcut hints. Computed once per process:
/// - macOS: `\u{2318}` (⌘)
/// - Omarchy (Linux with `~/.local/share/fonts/omarchy.ttf`): `\u{e900}`,
///   the Omarchy logo glyph the prefs Shortcuts pane already uses for SUPER.
/// - Other Linux: `Super`
/// - Windows: `Win`
fn super_glyph_for_menu() -> &'static str {
    use std::sync::OnceLock;
    static GLYPH: OnceLock<&'static str> = OnceLock::new();
    GLYPH.get_or_init(|| {
        if cfg!(target_os = "macos") {
            "\u{2318}"
        } else if cfg!(target_os = "windows") {
            "Win"
        } else if cfg!(target_os = "linux") {
            if omarchy_font_present() {
                "\u{e900}"
            } else {
                "Super"
            }
        } else {
            "Super"
        }
    })
}

fn omarchy_font_present() -> bool {
    std::env::var_os("HOME")
        .map(|h| std::path::PathBuf::from(h).join(".local/share/fonts/omarchy.ttf"))
        .map(|p| p.exists())
        .unwrap_or(false)
}

#[cfg(test)]
mod menu_shortcut_tests {
    use super::*;

    fn hint<'a>(items: &'a [HudContextMenuItem], label: &str) -> Option<&'a str> {
        items
            .iter()
            .find(|item| item.label == label)
            .and_then(|item| item.shortcut.as_deref())
    }

    #[test]
    fn menu_hints_follow_every_configured_shortcut() {
        let shortcuts = ShortcutSettings {
            toggle: "CTRL+SHIFT+ALT+SUPER+F".into(),
            restore_session: "ESC".into(),
            guide_horizontal: "CTRL+A".into(),
            guide_vertical: "ALT+B".into(),
            stuck_horizontal: "SUPER+C".into(),
            stuck_vertical: "SHIFT+D".into(),
            take_normal_screenshot: "CTRL+F12".into(),
            ..ShortcutSettings::default()
        };

        let items = build_hud_menu_items_from_settings(&shortcuts, "META");

        assert_eq!(hint(&items, "Add Horizontal Guide"), Some("⌃ A"));
        assert_eq!(hint(&items, "Add Vertical Guide"), Some("⌥ B"));
        assert_eq!(hint(&items, "Hold Horizontal Distance"), Some("META C"));
        assert_eq!(hint(&items, "Hold Vertical Distance"), Some("⇧ D"));
        assert_eq!(hint(&items, "Take Normal Screenshot"), Some("⌃ F12"));
        assert_eq!(hint(&items, "Enter Background Mode"), Some("⌃ ⇧ ⌥ META F"));
        assert_eq!(hint(&items, "Restore Last Session"), Some("⎋"));
        assert_eq!(hint(&items, "Preferences…"), None);
    }

    #[test]
    fn empty_or_invalid_binding_has_no_menu_hint() {
        let shortcuts = ShortcutSettings {
            guide_horizontal: String::new(),
            stuck_horizontal: "NOT_A_KEY".into(),
            ..ShortcutSettings::default()
        };

        let items = build_hud_menu_items_from_settings(&shortcuts, "META");

        assert_eq!(hint(&items, "Add Horizontal Guide"), None);
        assert_eq!(hint(&items, "Hold Horizontal Distance"), None);
    }

    #[test]
    fn menu_shortcut_formats_special_keys() {
        assert_eq!(
            format_menu_shortcut("CTRL+PLUS", "META").as_deref(),
            Some("⌃ +")
        );
        assert_eq!(
            format_menu_shortcut("SHIFT+LEFT", "META").as_deref(),
            Some("⇧ ←")
        );
        assert_eq!(
            format_menu_shortcut("ALT+SPACE", "META").as_deref(),
            Some("⌥ ␣")
        );
    }

    #[test]
    fn rebuilding_menu_reflects_new_settings() {
        let before = ShortcutSettings {
            guide_horizontal: "SHIFT+H".into(),
            ..ShortcutSettings::default()
        };
        let mut after = before.clone();
        after.guide_horizontal = "SHIFT+B".into();

        let before_items = build_hud_menu_items_from_settings(&before, "META");
        let after_items = build_hud_menu_items_from_settings(&after, "META");

        assert_eq!(hint(&before_items, "Add Horizontal Guide"), Some("⇧ H"));
        assert_eq!(hint(&after_items, "Add Horizontal Guide"), Some("⇧ B"));
    }
}

#[cfg(test)]
mod guide_lock_tests {
    use super::*;

    const CONTENT_HUG: SnappedRect = ((20.0, 30.0), (80.0, 70.0), (39.5, 59.5, 160.5, 140.5));

    fn held_rect() -> HeldRect {
        HeldRect {
            rect_start: (10.0, 20.0),
            rect_end: (30.0, 40.0),
            bounds_phys: (19.25, 39.25, 60.75, 80.75),
            camera_armed: false,
            color_alternate: false,
        }
    }

    fn resize_op(handle: ResizeHandle) -> ResizeOp {
        let rect = held_rect();
        ResizeOp {
            rect_idx: 0,
            handle,
            effective_handle: handle,
            initial_start: rect.rect_start,
            initial_end: rect.rect_end,
            initial_bounds_phys: rect.bounds_phys,
            initial_cursor: (10.0, 20.0),
            guide_locks: GuideSideLocks::default(),
        }
    }

    #[test]
    fn guide_sides_override_hugged_content_individually() {
        let locked = apply_guide_locks_with_scale(
            CONTENT_HUG,
            GuideSideLocks {
                left: Some(10.0),
                right: Some(90.0),
                ..GuideSideLocks::default()
            },
            2.0,
            2.0,
        );

        assert_eq!(locked.0, (10.0, 30.0));
        assert_eq!(locked.1, (90.0, 70.0));
        assert_eq!(locked.2, (19.5, 59.5, 180.5, 140.5));
    }

    #[test]
    fn all_four_guide_sides_beat_inner_content_at_fractional_scale() {
        let locked = apply_guide_locks_with_scale(
            CONTENT_HUG,
            GuideSideLocks {
                left: Some(10.2),
                top: Some(11.4),
                right: Some(90.2),
                bottom: Some(81.4),
            },
            1.5,
            1.25,
        );

        assert_eq!(locked.0, (10.2, 11.4));
        assert_eq!(locked.1, (90.2, 81.4));
        assert_eq!(locked.2, (14.5, 13.5, 135.5, 102.5));
    }

    #[test]
    fn reverse_drag_maps_endpoint_hits_to_normalized_sides() {
        let locks = guide_side_locks_for_drag(
            (90.0, 80.0),
            (10.0, 12.0),
            GuidePointSnap {
                x: Some(90.0),
                y: Some(80.0),
            },
            GuidePointSnap {
                x: Some(10.0),
                y: Some(12.0),
            },
        );

        assert_eq!(
            locks,
            GuideSideLocks {
                left: Some(10.0),
                top: Some(12.0),
                right: Some(90.0),
                bottom: Some(80.0),
            }
        );
    }

    #[test]
    fn no_guide_hit_leaves_shrink_result_byte_for_byte_unchanged() {
        let reversed: SnappedRect = ((80.0, 70.0), (20.0, 30.0), (39.5, 59.5, 160.5, 140.5));

        assert_eq!(
            apply_guide_locks_with_scale(reversed, GuideSideLocks::default(), 2.0, 2.0,),
            reversed
        );
    }

    #[test]
    fn crossed_resize_flips_the_effective_side_and_corner() {
        let mut side_rect = held_rect();
        let mut side = resize_op(ResizeHandle::Left);
        apply_resize(&mut side_rect, &mut side, (35.0, 20.0), &[], true);
        assert_eq!(side.effective_handle, ResizeHandle::Right);
        assert_eq!(side_rect.rect_start, (30.0, 20.0));
        assert_eq!(side_rect.rect_end, (35.0, 40.0));
        assert_eq!(side_rect.bounds_phys.1, side.initial_bounds_phys.1);
        assert_eq!(side_rect.bounds_phys.3, side.initial_bounds_phys.3);

        let mut corner_rect = held_rect();
        let mut corner = resize_op(ResizeHandle::TopLeft);
        apply_resize(&mut corner_rect, &mut corner, (35.0, 45.0), &[], true);
        assert_eq!(corner.effective_handle, ResizeHandle::BottomRight);
        assert_eq!(corner_rect.rect_start, (30.0, 40.0));
        assert_eq!(corner_rect.rect_end, (35.0, 45.0));
    }

    #[test]
    fn no_motion_resize_preserves_fractional_physical_bounds() {
        let mut rect = held_rect();
        let mut op = resize_op(ResizeHandle::TopLeft);
        let cursor = op.initial_cursor;

        apply_resize(&mut rect, &mut op, cursor, &[], true);

        assert_eq!(rect.bounds_phys, op.initial_bounds_phys);
        assert_eq!(op.effective_handle, ResizeHandle::TopLeft);
    }
}

fn toggle_measurement(
    session: &mut MeasureSession,
    content: MeasurementView,
    color_alternate: bool,
    prefs_accel: Option<Accelerator>,
) {
    let _ = toggle_measurement_with_frame(session, content, color_alternate, prefs_accel, None);
}

fn resolve_measurement_capture(
    platform: &dyn Platform,
    monitor: MonitorId,
    prepared_frame: Option<NativeFrame>,
    freeze_screen: bool,
) -> std::result::Result<(Option<NativeFrame>, Option<Frame>), vernier_platform::PlatformError> {
    match prepared_frame {
        Some(frame) => {
            let background = if freeze_screen {
                Some(frame.to_rgba_frame()?)
            } else {
                None
            };
            Ok((Some(frame), background))
        }
        None => match platform.capture_screen_native_synchronous(monitor) {
            Ok(frame) => {
                let background = if freeze_screen {
                    Some(frame.to_rgba_frame()?)
                } else {
                    None
                };
                Ok((Some(frame), background))
            }
            Err(error) => {
                log::warn!(
                    "measurement mode: ON (no frame yet — capture failed: {error}). \
                     Press 'r' once a frame is available."
                );
                Ok((None, None))
            }
        },
    }
}

/// Toggle measurement, optionally entering with a frame pinned by the shell
/// companion before its popup was mapped. `Some(frame)` is never allowed to
/// fall back to the capture backend: the exact prepared pixels must drive both
/// edge detection and the frozen background.
fn toggle_measurement_with_frame(
    session: &mut MeasureSession,
    content: MeasurementView,
    color_alternate: bool,
    prefs_accel: Option<Accelerator>,
    prepared_frame: Option<NativeFrame>,
) -> bool {
    // Every actual mode transition invalidates an unused companion frame,
    // including tray, hotkey, menu, and keyboard paths. Prepared activation
    // has already consumed its token before it reaches this function.
    session.prepared_activations.invalidate();
    let monitor = session.monitor;
    let platform = session.platform;
    let mode = &mut *session.mode;
    let overlay = &mut *session.overlay;
    let frozen_frame = &mut *session.frozen_frame;
    let capture_worker = &mut *session.capture_worker;
    let prefs_hotkey = &mut *session.prefs_hotkey;
    let MeasurementView {
        held_rects,
        guides,
        stuck_measurements,
    } = content;
    let fg = hud_foreground(color_alternate);
    if matches!(mode, InteractionMode::Idle) {
        // Going ON — recapture the screen for edge detection, restore
        // input grab, and re-render any persisted content alongside.
        // A passthrough overlay may still display retained measurements.
        // Keep those out of an ordinary Wayland activation capture too.
        let was_visible = overlay.is_visible();
        if cfg!(target_os = "linux") && was_visible && prepared_frame.is_none() {
            overlay.hide();
            std::thread::sleep(FREEZE_RECAPTURE_SETTLE);
        }
        let capture = resolve_measurement_capture(
            platform.as_ref(),
            monitor,
            prepared_frame,
            effective_freeze_screen(),
        );
        match capture {
            Ok((frame, background)) => {
                // Clear a previous background even if capture failed.
                overlay.set_background_frame(background);
                if let Some(frame) = frame {
                    log::info!(
                        "measurement mode: ON (frozen {}×{} {:?})",
                        frame.width,
                        frame.height,
                        frame.format
                    );
                    *frozen_frame = Some(frame);
                } else {
                    *frozen_frame = None;
                }
            }
            Err(e) => {
                // Conversion failures abort activation; ordinary capture
                // failures still enter without edge data or a background.
                if was_visible {
                    overlay.show();
                }
                log::warn!("measurement activation aborted: {e}");
                return false;
            }
        }
        // Live mode → spawn the background capture worker so cursor
        // moves don't stall behind `CGWindowListCreateImage`. Freeze
        // mode → leave it `None`; the frozen frame captured above is
        // all edge detection needs until the user toggles off.
        if !effective_freeze_screen() {
            *capture_worker = Some(CaptureWorker::start(
                Arc::clone(platform),
                monitor,
                LIVE_CAPTURE_INTERVAL,
            ));
        }
        // Sample the correction while Figma is still the frontmost app
        // and its plugin still holds an unrevoked lease; grabbing input
        // below can end both.
        latch_figma_correction();
        *mode = InteractionMode::Hover {
            cursor: Px::default(),
        };
        overlay.set_input_capturing(true);
        // Claim the prefs hotkey only while we're the active tool —
        // see the comment at the prefs_hotkey_accel declaration. A
        // missing accel (Hyprland, or a parse failure) means no-op.
        if prefs_hotkey.is_none() {
            if let Some(accel) = prefs_accel {
                match platform.register_hotkey(accel, "Vernier Preferences") {
                    Ok(id) => {
                        log::info!("prefs hotkey claimed for measure mode");
                        *prefs_hotkey = Some(id);
                    }
                    Err(e) => log::warn!("prefs hotkey register: {e:#}"),
                }
            }
        }
        let mut hud = Hud::hover((-100.0, -100.0));
        hud.foreground = fg;
        // `toggle_measurement` runs at mode transitions only; Alt's
        // momentary cursor-hide kicks in on the next PointerMove redraw.
        populate_hud_appearance(&mut hud, false);
        hud.held_rects = held_rects.to_vec();
        hud.guides = guides.to_vec();
        hud.stuck_measurements = stuck_measurements.to_vec();
        overlay.set_hud(Some(hud));
        overlay.show();
        return true;
    }
    // Stop the capture worker on every measure-mode OFF transition,
    // both passthrough-with-content and clean-exit. The thread joins
    // on the next iteration of its loop, which is at most
    // LIVE_CAPTURE_INTERVAL away.
    if let Some(w) = capture_worker.take() {
        w.stop();
    }
    // Release the prefs hotkey so other apps' Cmd+, works again
    // outside measure mode. Mirrors the enter-path registration —
    // see the comment at the prefs_hotkey_accel declaration.
    if let Some(id) = prefs_hotkey.take() {
        if let Err(e) = platform.unregister_hotkey(id) {
            log::warn!("prefs hotkey unregister: {e:#}");
        } else {
            log::info!("prefs hotkey released");
        }
    }
    let has_content =
        !held_rects.is_empty() || !guides.is_empty() || !stuck_measurements.is_empty();
    if has_content {
        // Going OFF with persisted content: drop the frozen frame and
        // switch the overlay into passthrough mode (no input grab, no
        // keyboard focus) so the desktop becomes interactive again
        // while the held content stays visible.
        log::info!(
            "measurement mode: OFF (persisting {} rect(s), {} guide(s), {} stuck)",
            held_rects.len(),
            guides.len(),
            stuck_measurements.len(),
        );
        *mode = InteractionMode::Idle;
        clear_figma_correction_latch();
        *frozen_frame = None;
        overlay.set_input_capturing(false);
        // Drop the snapshot so the desktop is visible again in
        // passthrough mode — the user explicitly wanted to interact
        // with their underlying apps but still see the persisted
        // measurement overlay.
        overlay.set_background_frame(None);
        let mut hud = Hud::hover((-1000.0, -1000.0));
        hud.kind = HudKind::None;
        hud.foreground = fg;
        populate_hud_appearance(&mut hud, false);
        hud.held_rects = held_rects.to_vec();
        hud.guides = guides.to_vec();
        hud.stuck_measurements = stuck_measurements.to_vec();
        overlay.set_hud(Some(hud));
    } else {
        // Going OFF clean: hide the overlay and detach all state.
        log::info!("measurement mode: OFF");
        *mode = InteractionMode::Idle;
        clear_figma_correction_latch();
        *frozen_frame = None;
        overlay.set_background_frame(None);
        overlay.hide();
        overlay.set_input_capturing(false);
        overlay.set_hud(None);
    }
    true
}

fn update_cursor_in_mode(mode: &mut InteractionMode, cursor_px: Px) {
    match mode {
        InteractionMode::Idle => {}
        InteractionMode::Hover { cursor }
        | InteractionMode::Drawing { cursor, .. }
        | InteractionMode::Held { cursor, .. } => {
            *cursor = cursor_px;
        }
    }
}

/// Build the HUD that matches the current `mode` and ship it to the
/// overlay. The caller is responsible for rate-limiting calls so we
/// don't flood the compositor with buffer commits.
///
/// In Hover mode this also runs live edge detection at the cursor
/// pixel, producing the four cardinal snap candidates that drive the
/// extending HUD lines.
fn refresh_hud(overlay: &mut vernier_platform::OverlayHandle, scene: &HudScene, x: f64, y: f64) {
    let HudScene {
        mode,
        frozen_frame,
        measurements:
            MeasurementView {
                held_rects,
                guides,
                stuck_measurements,
            },
        pending_guide,
        toast,
        tolerance,
        bias,
        screen: ScreenSize {
            w: screen_w,
            h: screen_h,
        },
        flags:
            HudFlags {
                color_alternate,
                align_mode,
                alt_held,
                stuck_drag_committed,
            },
        resize_handle,
        context_menu,
    } = *scene;
    let fg = hud_foreground(color_alternate);

    // While the context menu is open, freeze the live measurement at
    // the cursor's position when the menu opened — the crosshair, edge
    // ticks, and any cursor-driven hover state stop tracking the mouse
    // so the user can navigate menu rows without the readout jumping
    // around. The actual mouse position is still used for menu hover
    // (handled separately in the PointerMove path).
    let (x, y) = if let Some(m) = context_menu {
        m.cursor_at_open
    } else {
        (x, y)
    };
    let cursor_px = Px::new(x as i32, y as i32);
    // For pending guide placement, snap the position to the nearest
    // detected pixel edge on the relevant axis — unless Alt is
    // held, which falls back to free placement at the cursor.
    let (pending_x, pending_y) = if let Some(axis) = pending_guide {
        if alt_held {
            (x, y)
        } else {
            let edges = edges_for_hud(frozen_frame, x, y, tolerance, bias, guides, held_rects);
            match axis {
                GuideAxis::Horizontal => (x, snap_to_nearest_y_edge(y, &edges)),
                GuideAxis::Vertical => (snap_to_nearest_x_edge(x, &edges), y),
            }
        }
    } else {
        (x, y)
    };
    // Compose guides + pending guide. Mark the FIRST committed guide
    // the cursor is over as hovered so the renderer shows an X badge
    // (only one removal target at a time, prevents accidental clicks).
    let mut composed_guides =
        compose_guides(guides, pending_guide, pending_x, pending_y, color_alternate);
    if pending_guide.is_none() {
        let mut found = false;
        for g in composed_guides.iter_mut() {
            if !found && cursor_over_guide_line(cursor_px, g) {
                g.hovered = true;
                found = true;
            }
        }
    }
    // Same hover detection for stuck measurements. Suppressed while
    // a stuck-pill drag is committed: the pill is slaved to the
    // cursor, so the hit-box is trivially true; keeping hovered=false
    // here makes the renderer show the value text (not the × delete
    // glyph) for the duration of the drag.
    let mut composed_stuck: Vec<StuckMeasurement> = stuck_measurements.to_vec();
    if pending_guide.is_none() && !stuck_drag_committed {
        let stuck_bboxes = vernier_platform::placement::stuck_pill_bboxes(
            stuck_measurements,
            held_rects,
            &current_measurement_format(),
            screen_w as f64,
            screen_h as f64,
        );
        let mut found = false;
        for (i, s) in composed_stuck.iter_mut().enumerate() {
            if !found {
                if let Some(b) = stuck_bboxes.get(i) {
                    if cursor_over_stuck_pill_at(cursor_px, *b) {
                        s.hovered = true;
                        found = true;
                    }
                }
            }
        }
    }
    // Per-rect transient state: which pill the cursor is over, and
    // whether the cursor sits inside any rect at all (suppresses the
    // crosshair).
    let composed_rects: Vec<HeldRect> = held_rects
        .iter()
        .map(|r| HeldRect {
            rect_start: r.rect_start,
            rect_end: r.rect_end,
            bounds_phys: r.bounds_phys,
            color_alternate: r.color_alternate,
            camera_armed: cursor_over_pill(
                cursor_px,
                Px::new(r.rect_start.0 as i32, r.rect_start.1 as i32),
                Px::new(r.rect_end.0 as i32, r.rect_end.1 as i32),
            ),
        })
        .collect();
    // Show the arrow cursor (suppress crosshair) when the pointer is
    // over any element that responds to a click — held rect interior,
    // a hovered stuck-measurement pill, or a hovered guide line.
    let cursor_in_held = held_rects.iter().any(|r| {
        let rs = Px::new(r.rect_start.0 as i32, r.rect_start.1 as i32);
        let re = Px::new(r.rect_end.0 as i32, r.rect_end.1 as i32);
        // Either inside the rect itself OR hovering its pill
        // (the pill may sit below the rect when the rect is small)
        // — both cases want the arrow cursor.
        cursor_in_held_rect(cursor_px, rs, re) || cursor_over_pill(cursor_px, rs, re)
    });
    let hovered_guide = guides.iter().find(|g| cursor_over_guide_line(cursor_px, g));
    let over_guide_x = hovered_guide
        .map(|g| cursor_over_guide_x_badge(cursor_px, g, screen_w, screen_h))
        .unwrap_or(false);
    let stuck_bboxes_here = vernier_platform::placement::stuck_pill_bboxes(
        stuck_measurements,
        held_rects,
        &current_measurement_format(),
        screen_w as f64,
        screen_h as f64,
    );
    let any_stuck_hover = stuck_bboxes_here
        .iter()
        .any(|b| cursor_over_stuck_pill_at(cursor_px, *b));
    // Cursor swap: any X-to-remove element (held-rect pill, stuck
    // pill, guide X badge) becomes the arrow pointer. The guide line
    // body (between X and edges) becomes the matching resize cursor
    // — drag-to-relocate.
    // Resize cursor takes priority over arrow / move when active
    // (either a live drag is in progress or the cursor is hovering a
    // rect edge/corner). After that, guide-line hover gets a
    // direction-matching resize cursor; X-badge / pill / interior
    // hover get the arrow.
    let cursor_in_rect =
        (cursor_in_held || any_stuck_hover || over_guide_x) && resize_handle.is_none();
    let resize_cursor_kind = resize_handle.map(handle_to_cursor_kind).or_else(|| {
        if !over_guide_x {
            hovered_guide.map(|g| match g.axis {
                GuideAxis::Horizontal => CursorKind::ResizeNS,
                GuideAxis::Vertical => CursorKind::ResizeEW,
            })
        } else {
            None
        }
    });

    // Right-click context menu: built once here and attached to
    // whichever HUD the regular branches end up producing. The menu
    // stacks on top of the live measurement crosshair / held content,
    // so the user can read measurements while picking actions.
    let menu_for_hud = context_menu.map(|m| HudContextMenu {
        origin: m.origin,
        width: MENU_WIDTH_LOGICAL,
        items: build_hud_menu_items(),
        hovered: m.hovered,
    });
    // While placing a guide, suppress the measurement crosshair —
    // only the guide line(s) should be visible. Crosshairs return as
    // soon as the guide is committed (pending_guide → None).
    if let Some(axis) = pending_guide {
        let mut hud = Hud::hover((x, y));
        hud.kind = HudKind::None;
        hud.foreground = fg;
        populate_hud_appearance(&mut hud, alt_held);
        hud.toast = toast.cloned();
        hud.guides = composed_guides;
        hud.stuck_measurements = composed_stuck;
        hud.held_rects = composed_rects;
        hud.cursor_in_rect = cursor_in_rect;
        // Resize cursor matching the axis the new guide will move
        // along. Suppressed when ALT is held so the user can read
        // pixels under the cursor (matches the cursor-hide in Hover
        // / Held modes).
        if !alt_held {
            hud.move_cursor_at = Some((pending_x, pending_y));
            hud.cursor_kind = match axis {
                GuideAxis::Horizontal => CursorKind::ResizeNS,
                GuideAxis::Vertical => CursorKind::ResizeEW,
            };
        }
        hud.context_menu = menu_for_hud.clone();
        overlay.set_hud(Some(hud));
        return;
    }
    match mode {
        InteractionMode::Idle => {
            // Idle daemon shouldn't normally reach here, but if it
            // does (e.g. a stray PointerMove during teardown) just
            // push an empty HUD with the menu attached so the menu
            // still draws if someone opened it via tray.
            if menu_for_hud.is_some() {
                let mut hud = Hud::hover((x, y));
                hud.kind = HudKind::None;
                hud.foreground = fg;
                populate_hud_appearance(&mut hud, alt_held);
                hud.toast = toast.cloned();
                hud.guides = composed_guides;
                hud.stuck_measurements = composed_stuck;
                hud.held_rects = composed_rects;
                hud.context_menu = menu_for_hud;
                overlay.set_hud(Some(hud));
            }
        }
        InteractionMode::Hover { .. } | InteractionMode::Held { .. } => {
            // Shift-held alignment mode: extend the live axis lines
            // to the screen edges (no edge-snap clamping), but keep
            // every other affordance — pills, X badges, hover text
            // swaps — fully interactive.
            let edges = if align_mode {
                [None; 4]
            } else {
                edges_for_hud(frozen_frame, x, y, tolerance, bias, guides, held_rects)
            };
            let mut hud = Hud {
                kind: HudKind::Hover {
                    cursor: (x, y),
                    edges,
                },
                ..Hud::hover((x, y))
            };
            hud.foreground = fg;
            populate_hud_appearance(&mut hud, alt_held);
            hud.toast = toast.cloned();
            hud.guides = composed_guides.clone();
            hud.stuck_measurements = composed_stuck.clone();
            hud.held_rects = composed_rects.clone();
            hud.cursor_in_rect = cursor_in_rect;
            hud.align_mode = align_mode;
            // Suppress custom move/resize cursors while the context
            // menu is open — the system arrow takes over so the menu
            // is comfortable to point at.
            if menu_for_hud.is_none() {
                if let Some(kind) = resize_cursor_kind {
                    hud.move_cursor_at = Some((x, y));
                    hud.cursor_kind = kind;
                }
            }
            hud.context_menu = menu_for_hud.clone();
            overlay.set_hud(Some(hud));
        }
        InteractionMode::Drawing { start, .. } => {
            let mut hud = Hud::hover((x, y));
            hud.foreground = fg;
            populate_hud_appearance(&mut hud, alt_held);
            if has_drag_distance(start.cursor, cursor_px) {
                let start_pos = (start.pixel.x as f64, start.pixel.y as f64);
                // Snap the moving end of the rect to nearby guides on
                // each axis. Alt disables snap for free placement.
                let (cx, cy) = if alt_held {
                    (x, y)
                } else {
                    (snap_x_to_guides(x, guides), snap_y_to_guides(y, guides))
                };
                hud.kind = HudKind::Drawing {
                    start: start_pos,
                    cursor: (cx, cy),
                };
            } else {
                // Below the drag threshold the rect would just be a
                // 1×1 dot — fall back to the live measurement HUD so a
                // mis-click looks identical to hovering.
                let edges = edges_for_hud(frozen_frame, x, y, tolerance, bias, guides, held_rects);
                hud.kind = HudKind::Hover {
                    cursor: (x, y),
                    edges,
                };
            }
            hud.toast = toast.cloned();
            hud.guides = composed_guides.clone();
            hud.stuck_measurements = composed_stuck;
            hud.held_rects = composed_rects;
            hud.cursor_in_rect = cursor_in_rect;
            hud.context_menu = menu_for_hud.clone();
            overlay.set_hud(Some(hud));
        }
    }
}

/// Combine committed guides with the in-flight pending guide (if any)
/// into a single list for the renderer. The pending guide tracks the
/// cursor live until the user clicks to commit it.
/// Flip a guide axis. Horizontal ↔ Vertical. Used by the SHIFT-flip
/// behavior in pending guide mode.
fn flip_axis(axis: GuideAxis) -> GuideAxis {
    match axis {
        GuideAxis::Horizontal => GuideAxis::Vertical,
        GuideAxis::Vertical => GuideAxis::Horizontal,
    }
}

fn compose_guides(
    committed: &[Guide],
    pending: Option<GuideAxis>,
    x: f64,
    y: f64,
    pending_color_alternate: bool,
) -> Vec<Guide> {
    let mut out: Vec<Guide> = committed.to_vec();
    if let Some(axis) = pending {
        let position = match axis {
            GuideAxis::Horizontal => y as i32,
            GuideAxis::Vertical => x as i32,
        };
        out.push(Guide {
            axis,
            position,
            color_alternate: pending_color_alternate,
            hovered: false,
        });
    }
    out
}

/// Run `detect_hud_edges` against the frozen frame, then fold any
/// committed guides in as additional edge candidates. Guides clamp
/// the axis lines: if a guide is nearer than the detected pixel edge
/// on a given side, the line snaps to the guide instead.
fn edges_for_hud(
    frozen_frame: Option<&NativeFrame>,
    x: f64,
    y: f64,
    tolerance: u32,
    bias: EdgeBias,
    guides: &[Guide],
    held_rects: &[HeldRect],
) -> [Option<HudEdge>; 4] {
    let mut edges = frozen_frame
        .and_then(|f| detect_hud_edges(f, x, y, tolerance, bias))
        .unwrap_or([None; 4]);
    apply_guides_to_edges(&mut edges, guides, x, y);
    apply_held_rects_to_edges(&mut edges, held_rects, x, y);
    edges
}

/// Snap a horizontal-guide y position to the nearest detected
/// up/down edge if it's within 8 logical px; otherwise return the
/// raw cursor y.
fn snap_to_nearest_y_edge(cursor_y: f64, edges: &[Option<HudEdge>; 4]) -> f64 {
    const SNAP_PX: f64 = 8.0;
    let mut best = cursor_y;
    let mut best_d = SNAP_PX;
    if let Some(up) = edges[2] {
        let d = (cursor_y - up.position.1).abs();
        if d < best_d {
            best_d = d;
            best = up.position.1;
        }
    }
    if let Some(down) = edges[3] {
        let d = (cursor_y - down.position.1).abs();
        if d < best_d {
            best = down.position.1;
        }
    }
    best
}

/// Same as [`snap_to_nearest_y_edge`] but for vertical guides — snaps
/// the cursor's x to the nearest left/right edge within 8 logical px.
fn snap_to_nearest_x_edge(cursor_x: f64, edges: &[Option<HudEdge>; 4]) -> f64 {
    const SNAP_PX: f64 = 8.0;
    let mut best = cursor_x;
    let mut best_d = SNAP_PX;
    if let Some(left) = edges[0] {
        let d = (cursor_x - left.position.0).abs();
        if d < best_d {
            best_d = d;
            best = left.position.0;
        }
    }
    if let Some(right) = edges[1] {
        let d = (cursor_x - right.position.0).abs();
        if d < best_d {
            best = right.position.0;
        }
    }
    best
}

/// Default snap threshold for mid-drag and end-of-drag guide snap.
/// Tight enough that the moving corner doesn't feel "stuck" when the
/// user is dragging past a guide intentionally.
const SNAP_PX_DEFAULT: f64 = 8.0;

/// Wider snap threshold used at the *start* of a drag — when the user
/// is committing to a corner position with no visual mid-drag
/// feedback yet, a generous magnet helps them land on the guide
/// intersection without precise aim. 30 px is the working value
/// (matches Figma/Sketch's "snap zone" for object creation).
const SNAP_PX_START_DRAG: f64 = 30.0;

#[derive(Debug, Clone, Copy, PartialEq)]
struct GuideAxisSnap {
    value: f64,
    guide: Option<f64>,
}

/// Snap an x coordinate to the nearest vertical guide within
/// `threshold_px` logical px. No-op when `general.snap_to_guides`
/// is off. Used while drawing or resizing held rects so edges align
/// cleanly with reference guides.
fn snap_x_to_guides_within_hit(x: f64, guides: &[Guide], threshold_px: f64) -> GuideAxisSnap {
    if !current_settings().general.snap_to_guides {
        return GuideAxisSnap {
            value: x,
            guide: None,
        };
    }
    let mut best = x;
    let mut best_d = threshold_px;
    let mut hit = None;
    for g in guides.iter().filter(|g| g.axis == GuideAxis::Vertical) {
        let d = (x - g.position as f64).abs();
        if d < best_d {
            best_d = d;
            best = g.position as f64;
            hit = Some(best);
        }
    }
    GuideAxisSnap {
        value: best,
        guide: hit,
    }
}

fn snap_x_to_guides_within(x: f64, guides: &[Guide], threshold_px: f64) -> f64 {
    snap_x_to_guides_within_hit(x, guides, threshold_px).value
}

/// Mirror of [`snap_x_to_guides_within`] for horizontal guides.
fn snap_y_to_guides_within_hit(y: f64, guides: &[Guide], threshold_px: f64) -> GuideAxisSnap {
    if !current_settings().general.snap_to_guides {
        return GuideAxisSnap {
            value: y,
            guide: None,
        };
    }
    let mut best = y;
    let mut best_d = threshold_px;
    let mut hit = None;
    for g in guides.iter().filter(|g| g.axis == GuideAxis::Horizontal) {
        let d = (y - g.position as f64).abs();
        if d < best_d {
            best_d = d;
            best = g.position as f64;
            hit = Some(best);
        }
    }
    GuideAxisSnap {
        value: best,
        guide: hit,
    }
}

fn snap_y_to_guides_within(y: f64, guides: &[Guide], threshold_px: f64) -> f64 {
    snap_y_to_guides_within_hit(y, guides, threshold_px).value
}

/// Convenience: default-threshold (`SNAP_PX_DEFAULT`) snap. Used by
/// the mid-drag / end-of-drag / resize paths.
fn snap_x_to_guides(x: f64, guides: &[Guide]) -> f64 {
    snap_x_to_guides_within(x, guides, SNAP_PX_DEFAULT)
}

fn snap_y_to_guides(y: f64, guides: &[Guide]) -> f64 {
    snap_y_to_guides_within(y, guides, SNAP_PX_DEFAULT)
}

/// Assign endpoint guide hits to normalized rectangle sides. This is
/// deliberately based on the snapped endpoint positions, so reverse
/// drags preserve the correct left/right and top/bottom provenance.
fn guide_side_locks_for_drag(
    start: (f64, f64),
    end: (f64, f64),
    start_guides: GuidePointSnap,
    end_guides: GuidePointSnap,
) -> GuideSideLocks {
    let (left, right) = if start.0 <= end.0 {
        (start_guides.x, end_guides.x)
    } else {
        (end_guides.x, start_guides.x)
    };
    let (top, bottom) = if start.1 <= end.1 {
        (start_guides.y, end_guides.y)
    } else {
        (end_guides.y, start_guides.y)
    };
    GuideSideLocks {
        left,
        top,
        right,
        bottom,
    }
}

/// Snapshot the current axis distance into a [`StuckMeasurement`].
/// Uses whatever edges the cursor is sitting between (detected pixels +
/// guide-clamps); falls back to the surface bounds when an edge is
/// missing on a side so the user always gets a meaningful value.
fn freeze_axis_measurement(
    axis: GuideAxis,
    x: f64,
    y: f64,
    edges: &[Option<HudEdge>; 4],
    surface_w: u32,
    surface_h: u32,
    color_alternate: bool,
) -> StuckMeasurement {
    // The measured length is a physical-pixel span derived from the
    // two edges' `pos_phys` boundaries. `start`/`end` (logical) are
    // kept only so the renderer can draw the line; the displayed value
    // comes from `len_phys`.
    //
    // `pos_phys` is already the localized half-pixel boundary, so the
    // span is `far - near` directly — no fence-post `+1`. When an end
    // falls through to the screen border, the fallback is that
    // border's boundary (a half-pixel line just outside the buffer).
    let scale = primary_scale_factor();
    match axis {
        GuideAxis::Vertical => {
            let up = edges[2].map(|e| e.position.1).unwrap_or(0.0);
            let down = edges[3].map(|e| e.position.1).unwrap_or(surface_h as f64);
            let up_phys = edges[2].map(|e| e.pos_phys.1);
            let down_phys = edges[3].map(|e| e.pos_phys.1);
            let len_phys = inclusive_span_phys(
                up_phys,
                -0.5,
                down_phys,
                (surface_h as f64 * scale).round() - 0.5,
            );
            StuckMeasurement {
                axis,
                at: x,
                start: up,
                end: down,
                len_phys,
                pill_offset: (0.0, 0.0),
                color_alternate,
                hovered: false,
            }
        }
        GuideAxis::Horizontal => {
            let left = edges[0].map(|e| e.position.0).unwrap_or(0.0);
            let right = edges[1].map(|e| e.position.0).unwrap_or(surface_w as f64);
            let left_phys = edges[0].map(|e| e.pos_phys.0);
            let right_phys = edges[1].map(|e| e.pos_phys.0);
            let len_phys = inclusive_span_phys(
                left_phys,
                -0.5,
                right_phys,
                (surface_w as f64 * scale).round() - 0.5,
            );
            StuckMeasurement {
                axis,
                at: y,
                start: left,
                end: right,
                len_phys,
                pill_offset: (0.0, 0.0),
                color_alternate,
                hovered: false,
            }
        }
    }
}

/// Physical-pixel length between a `near` edge boundary and a `far`
/// edge boundary.
///
/// Edge boundaries are the localized half-pixel lines bracketing the
/// content (see [`HudEdge::pos_phys`]), so the span is simply
/// `far - near` — no fence-post `+1`. A missing end falls back to the
/// screen border boundary; `near_fallback` / `far_fallback` are those
/// border boundaries (half-pixel lines just outside the buffer).
fn inclusive_span_phys(
    near: Option<f64>,
    near_fallback: f64,
    far: Option<f64>,
    far_fallback: f64,
) -> f64 {
    let near_pos = near.unwrap_or(near_fallback);
    let far_pos = far.unwrap_or(far_fallback);
    (far_pos - near_pos).abs()
}

/// Mutate `edges` so each guide that lies between the cursor and an
/// existing edge takes that edge's slot — effectively making guides
/// behave like detected pixel boundaries. Slot order matches
/// [`detect_edges`]: 0=Left, 1=Right, 2=Up, 3=Down.
fn apply_guides_to_edges(edges: &mut [Option<HudEdge>; 4], guides: &[Guide], x: f64, y: f64) {
    // Guide positions are integer LOGICAL pixels; fold them into the
    // physical-pixel measurement space exactly once here (rounded).
    // The measured-axis coordinate is then nudged ±0.5 to the guide
    // line's OUTWARD side — `-0.5` for a near (Left/Up) edge, `+0.5`
    // for a far (Right/Down) edge — so it reads as a half-pixel
    // boundary like a detected edge, and a guide-to-guide span keeps
    // its inclusive `far - near + 1` count under the boundary model.
    let scale = primary_scale_factor();
    let to_phys = |logical: f64| (logical * scale).round();
    for guide in guides {
        match guide.axis {
            GuideAxis::Vertical => {
                let dx = guide.position as f64 - x;
                if dx <= -1.0 {
                    let dist = (-dx) as u32;
                    if edges[0].is_none_or(|e| e.distance_px > dist) {
                        edges[0] = Some(HudEdge {
                            axis: HudAxis::Left,
                            position: (guide.position as f64, y),
                            pos_phys: (to_phys(guide.position as f64) - 0.5, to_phys(y)),
                            distance_px: dist,
                        });
                    }
                } else if dx >= 1.0 {
                    let dist = dx as u32;
                    if edges[1].is_none_or(|e| e.distance_px > dist) {
                        edges[1] = Some(HudEdge {
                            axis: HudAxis::Right,
                            position: (guide.position as f64, y),
                            pos_phys: (to_phys(guide.position as f64) + 0.5, to_phys(y)),
                            distance_px: dist,
                        });
                    }
                }
            }
            GuideAxis::Horizontal => {
                let dy = guide.position as f64 - y;
                if dy <= -1.0 {
                    let dist = (-dy) as u32;
                    if edges[2].is_none_or(|e| e.distance_px > dist) {
                        edges[2] = Some(HudEdge {
                            axis: HudAxis::Up,
                            position: (x, guide.position as f64),
                            pos_phys: (to_phys(x), to_phys(guide.position as f64) - 0.5),
                            distance_px: dist,
                        });
                    }
                } else if dy >= 1.0 {
                    let dist = dy as u32;
                    if edges[3].is_none_or(|e| e.distance_px > dist) {
                        edges[3] = Some(HudEdge {
                            axis: HudAxis::Down,
                            position: (x, guide.position as f64),
                            pos_phys: (to_phys(x), to_phys(guide.position as f64) + 0.5),
                            distance_px: dist,
                        });
                    }
                }
            }
        }
    }
}

/// Merge the four sides of every committed held rect into the edge
/// quad as snap targets, mirroring [`apply_guides_to_edges`].
///
/// Held rects are Vernier overlay geometry — they're never part of
/// the frozen screen capture `detect_hud_edges` scans — so without
/// this a live measurement sails straight through a rectangle the
/// user just drew. A rect's vertical sides only count while the
/// cursor sits within its vertical span (likewise its horizontal
/// sides within the horizontal span), so a side acts as an edge only
/// where a pixel-detection ray would actually have crossed it.
///
/// The drawn `position` lands one logical pixel *inside* the rect
/// border, stepping back into the anchor region — the same one-pixel
/// step `convert_edges_to_surface` applies to detected pixel edges —
/// so the measurement line stops just short of the border instead of
/// drawing on top of it. That inset is a RENDERING concern only:
/// `pos_phys` carries the rect's localized physical-pixel edge
/// boundary (straight from `bounds_phys`) so the measured value is
/// exact.
fn apply_held_rects_to_edges(
    edges: &mut [Option<HudEdge>; 4],
    held_rects: &[HeldRect],
    x: f64,
    y: f64,
) {
    // No-op when the user has turned object snapping off in prefs.
    if !current_settings().general.snap_to_objects {
        return;
    }
    for rect in held_rects {
        let min_x = rect.rect_start.0.min(rect.rect_end.0);
        let max_x = rect.rect_start.0.max(rect.rect_end.0);
        let min_y = rect.rect_start.1.min(rect.rect_end.1);
        let max_y = rect.rect_start.1.max(rect.rect_end.1);
        let (px_left, px_top, px_right, px_bot) = rect.bounds_phys;
        // Left/right sides snap horizontally — only while the cursor
        // is level with the rect.
        if y >= min_y && y <= max_y {
            for (side_x, side_px) in [(min_x, px_left), (max_x, px_right)] {
                let dx = side_x - x;
                if dx <= -1.0 {
                    // Side is left of the cursor: step the drawn snap
                    // one px right (toward the cursor) so the line
                    // stops before the border, not on it. `pos_phys`
                    // stays the exact border pixel.
                    let dist = ((-dx) as u32).saturating_sub(1);
                    if edges[0].is_none_or(|e| e.distance_px > dist) {
                        edges[0] = Some(HudEdge {
                            axis: HudAxis::Left,
                            position: (side_x + 1.0, y),
                            pos_phys: (side_px, edge_pos_phys_y(edges, y)),
                            distance_px: dist,
                        });
                    }
                } else if dx >= 1.0 {
                    let dist = (dx as u32).saturating_sub(1);
                    if edges[1].is_none_or(|e| e.distance_px > dist) {
                        edges[1] = Some(HudEdge {
                            axis: HudAxis::Right,
                            position: (side_x - 1.0, y),
                            pos_phys: (side_px, edge_pos_phys_y(edges, y)),
                            distance_px: dist,
                        });
                    }
                }
            }
        }
        // Top/bottom sides snap vertically — only while the cursor is
        // within the rect's horizontal span.
        if x >= min_x && x <= max_x {
            for (side_y, side_py) in [(min_y, px_top), (max_y, px_bot)] {
                let dy = side_y - y;
                if dy <= -1.0 {
                    let dist = ((-dy) as u32).saturating_sub(1);
                    if edges[2].is_none_or(|e| e.distance_px > dist) {
                        edges[2] = Some(HudEdge {
                            axis: HudAxis::Up,
                            position: (x, side_y + 1.0),
                            pos_phys: (edge_pos_phys_x(edges, x), side_py),
                            distance_px: dist,
                        });
                    }
                } else if dy >= 1.0 {
                    let dist = (dy as u32).saturating_sub(1);
                    if edges[3].is_none_or(|e| e.distance_px > dist) {
                        edges[3] = Some(HudEdge {
                            axis: HudAxis::Down,
                            position: (x, side_y - 1.0),
                            pos_phys: (edge_pos_phys_x(edges, x), side_py),
                            distance_px: dist,
                        });
                    }
                }
            }
        }
    }
}

/// Physical-pixel x for a cursor-anchored edge. The perpendicular
/// coordinate of a held-rect snap edge only matters for drawing the
/// tick mark, so derive it from the cursor's logical x.
fn edge_pos_phys_x(_edges: &[Option<HudEdge>; 4], x: f64) -> f64 {
    (x * primary_scale_factor()).round()
}

/// Physical-pixel y for a cursor-anchored edge — companion to
/// [`edge_pos_phys_x`].
fn edge_pos_phys_y(_edges: &[Option<HudEdge>; 4], y: f64) -> f64 {
    (y * primary_scale_factor()).round()
}

/// True when the cursor is over the W×H / camera-icon pill of any
/// held rect. The pill is the click target for capturing a sub-screen
/// screenshot of that rect, so the system pointer becomes a
/// pointing hand here to advertise clickability.
fn cursor_over_any_camera_pill(cursor_px: Px, held_rects: &[HeldRect]) -> bool {
    held_rects.iter().any(|r| {
        let rs = Px::new(r.rect_start.0 as i32, r.rect_start.1 as i32);
        let re = Px::new(r.rect_end.0 as i32, r.rect_end.1 as i32);
        cursor_over_pill(cursor_px, rs, re)
    })
}

/// True when `cursor` (logical pixels) sits inside the W×H pill area
/// of the held rectangle. The pill follows the same below-vs-inside
/// rule as the renderer (small rects → pill below; ≥70×35 → pill
/// centered inside) so the hit zone tracks the actual UI element
/// rather than a fixed offset from the rect center.
fn cursor_over_pill(cursor: Px, rect_start: Px, rect_end: Px) -> bool {
    let lo_x = rect_start.x.min(rect_end.x);
    let hi_x = rect_start.x.max(rect_end.x);
    let lo_y = rect_start.y.min(rect_end.y);
    let hi_y = rect_start.y.max(rect_end.y);
    let rw = hi_x - lo_x;
    let rh = hi_y - lo_y;
    let pill_below = rw < 70 || rh < 35;
    let pill_cx = (lo_x + hi_x) / 2;
    let pill_cy = if pill_below {
        // Pill is anchored 8 logical px below the rect, with the
        // pill itself ~18 logical px tall (text + padding) — center
        // sits ~17 px below the bottom edge.
        hi_y + 17
    } else {
        (lo_y + hi_y) / 2
    };
    const HALF_W: i32 = 50;
    const HALF_H: i32 = 11;
    cursor.x >= pill_cx - HALF_W
        && cursor.x <= pill_cx + HALF_W
        && cursor.y >= pill_cy - HALF_H
        && cursor.y <= pill_cy + HALF_H
}

/// Minimum drag distance (logical pixels) before a press becomes a
/// drawing rectangle. A bare click below this threshold collapses
/// back to Hover so the user doesn't get a 1×1 red dot from a
/// mis-click.
const DRAG_THRESHOLD_PX: i32 = 2;

fn has_drag_distance(start: Px, cursor: Px) -> bool {
    (start.x - cursor.x).abs() >= DRAG_THRESHOLD_PX
        || (start.y - cursor.y).abs() >= DRAG_THRESHOLD_PX
}

/// True when `cursor` is within a small distance of a guide line.
/// The hover threshold is generous (4 logical px) because the line
/// itself is only 1 physical px wide and we want clicks-to-remove to
/// feel forgiving.
fn cursor_over_guide_line(cursor: Px, g: &Guide) -> bool {
    const HOVER_PX: i32 = 4;
    match g.axis {
        GuideAxis::Horizontal => (cursor.y - g.position).abs() <= HOVER_PX,
        GuideAxis::Vertical => (cursor.x - g.position).abs() <= HOVER_PX,
    }
}

/// True when `cursor` is over the X-to-remove badge on a hovered
/// guide. The badge sits at the line's midpoint on the perpendicular
/// axis (screen center along the guide's free axis) — same place the
/// renderer draws it.
fn cursor_over_guide_x_badge(cursor: Px, g: &Guide, screen_w: i32, screen_h: i32) -> bool {
    let (bx, by) = match g.axis {
        GuideAxis::Horizontal => (screen_w / 2, g.position),
        GuideAxis::Vertical => (g.position, screen_h / 2),
    };
    // Pill bounds: ~22 wide × ~14 tall logical (matches stuck pill
    // for "0"). Hit area generous enough for an easy click target.
    const HALF_W: i32 = 13;
    const HALF_H: i32 = 9;
    (cursor.x - bx).abs() <= HALF_W && (cursor.y - by).abs() <= HALF_H
}

/// True when `cursor` is inside the bounding box of a stuck
/// measurement's value pill. Pill bounds are estimated from the
/// digit count of the value text and the constants used by the
/// renderer (TEXT_STUCK_LOGICAL_PX = 10, proportional padding).
fn cursor_over_stuck_pill_at(cursor: Px, bbox: vernier_platform::placement::PillRect) -> bool {
    let cx = cursor.x as f64;
    let cy = cursor.y as f64;
    cx >= bbox.x && cx <= bbox.x + bbox.w && cy >= bbox.y && cy <= bbox.y + bbox.h
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResizeHandle {
    Top,
    Right,
    Bottom,
    Left,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

fn flip_resize_handle_x(handle: ResizeHandle) -> ResizeHandle {
    use ResizeHandle::*;
    match handle {
        Left => Right,
        Right => Left,
        TopLeft => TopRight,
        TopRight => TopLeft,
        BottomLeft => BottomRight,
        BottomRight => BottomLeft,
        Top | Bottom => handle,
    }
}

fn flip_resize_handle_y(handle: ResizeHandle) -> ResizeHandle {
    use ResizeHandle::*;
    match handle {
        Top => Bottom,
        Bottom => Top,
        TopLeft => BottomLeft,
        TopRight => BottomRight,
        BottomLeft => TopLeft,
        BottomRight => TopRight,
        Left | Right => handle,
    }
}

/// A guide captured on each axis at one drag endpoint. Keeping this
/// provenance separate from the snapped coordinate matters when the
/// pointer lands exactly on the guide (snapped and raw values are then
/// equal, but the guide must still outrank content hugging).
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct GuidePointSnap {
    x: Option<f64>,
    y: Option<f64>,
}

/// Guide-authoritative sides after normalizing a rectangle to
/// left/top/right/bottom order.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct GuideSideLocks {
    left: Option<f64>,
    top: Option<f64>,
    right: Option<f64>,
    bottom: Option<f64>,
}

impl GuideSideLocks {
    fn is_empty(self) -> bool {
        self.left.is_none() && self.top.is_none() && self.right.is_none() && self.bottom.is_none()
    }
}

#[derive(Debug, Clone, Copy)]
struct ResizeOp {
    rect_idx: usize,
    handle: ResizeHandle,
    effective_handle: ResizeHandle,
    initial_start: (f64, f64),
    initial_end: (f64, f64),
    initial_bounds_phys: (f64, f64, f64, f64),
    initial_cursor: (f64, f64),
    guide_locks: GuideSideLocks,
}

/// Hit-test the cursor against a held rect's resize handles. Corners
/// take priority over edges. Returns `None` if the cursor isn't on
/// any handle (in which case the click is interior — remove — or
/// outside the rect entirely).
fn cursor_over_rect_handle(cursor: Px, rect_start: Px, rect_end: Px) -> Option<ResizeHandle> {
    let lo_x = rect_start.x.min(rect_end.x);
    let hi_x = rect_start.x.max(rect_end.x);
    let lo_y = rect_start.y.min(rect_end.y);
    let hi_y = rect_start.y.max(rect_end.y);
    const CORNER_PX: i32 = 7;
    const EDGE_PX: i32 = 4;
    if cursor.x < lo_x - EDGE_PX
        || cursor.x > hi_x + EDGE_PX
        || cursor.y < lo_y - EDGE_PX
        || cursor.y > hi_y + EDGE_PX
    {
        return None;
    }
    let near_left = (cursor.x - lo_x).abs() <= CORNER_PX;
    let near_right = (cursor.x - hi_x).abs() <= CORNER_PX;
    let near_top = (cursor.y - lo_y).abs() <= CORNER_PX;
    let near_bottom = (cursor.y - hi_y).abs() <= CORNER_PX;
    if near_left && near_top {
        return Some(ResizeHandle::TopLeft);
    }
    if near_right && near_top {
        return Some(ResizeHandle::TopRight);
    }
    if near_left && near_bottom {
        return Some(ResizeHandle::BottomLeft);
    }
    if near_right && near_bottom {
        return Some(ResizeHandle::BottomRight);
    }
    let on_left = (cursor.x - lo_x).abs() <= EDGE_PX && cursor.y > lo_y && cursor.y < hi_y;
    let on_right = (cursor.x - hi_x).abs() <= EDGE_PX && cursor.y > lo_y && cursor.y < hi_y;
    let on_top = (cursor.y - lo_y).abs() <= EDGE_PX && cursor.x > lo_x && cursor.x < hi_x;
    let on_bottom = (cursor.y - hi_y).abs() <= EDGE_PX && cursor.x > lo_x && cursor.x < hi_x;
    if on_top {
        return Some(ResizeHandle::Top);
    }
    if on_bottom {
        return Some(ResizeHandle::Bottom);
    }
    if on_left {
        return Some(ResizeHandle::Left);
    }
    if on_right {
        return Some(ResizeHandle::Right);
    }
    None
}

fn handle_to_cursor_kind(handle: ResizeHandle) -> CursorKind {
    use ResizeHandle::*;
    match handle {
        Top | Bottom => CursorKind::ResizeNS,
        Left | Right => CursorKind::ResizeEW,
        TopLeft | BottomRight => CursorKind::ResizeNWSE,
        TopRight | BottomLeft => CursorKind::ResizeNESW,
    }
}

/// True when the compositor's theme cursor should show over the
/// overlay — i.e. the user is hovering a clickable element (X badge,
/// pill, rect interior) and we're NOT in a state that demands a
/// custom cursor (guide line drag, rect resize, guide placement).
///
/// Whether the compositor should draw its theme pointer over the
/// overlay. Returns `true` when the cursor sits on an interactive
/// affordance (held rect, guide badge, stuck pill, menu) and `false`
/// when Vernier draws its own custom cursor instead. Holding ALT
/// also returns `false` so the OS pointer hides momentarily for
/// precise reads (paired with `populate_hud_appearance` suppressing
/// Vernier's own crosshair).
fn want_system_pointer(
    cursor_px: Px,
    measurements: MeasurementView,
    screen: ScreenSize,
    gate: PointerGate,
) -> bool {
    let MeasurementView {
        held_rects,
        guides,
        stuck_measurements,
    } = measurements;
    let ScreenSize {
        w: screen_w,
        h: screen_h,
    } = screen;
    let PointerGate {
        pending_guide,
        dragging_guide,
        resizing,
        resize_handle,
        menu_open,
        alt_held,
        stuck_drag_committed,
    } = gate;
    // Holding ALT hides everything cursor-related so the user can
    // read the pixels under their cursor. The menu still gets the
    // pointer (the row hover otherwise becomes invisible).
    if alt_held && !menu_open {
        return false;
    }
    // The context menu always wants the system arrow, even when it
    // overlaps clickable elements underneath.
    if menu_open {
        return true;
    }
    // Mid-drag on a stuck pill: the pill is the visual feedback, so
    // a cursor on top of it would just be clutter.
    if stuck_drag_committed {
        return false;
    }
    if pending_guide.is_some()
        || dragging_guide.is_some()
        || resizing.is_some()
        || resize_handle.is_some()
    {
        return false;
    }
    let on_guide_x = guides
        .iter()
        .any(|g| cursor_over_guide_x_badge(cursor_px, g, screen_w, screen_h));
    let on_guide_line = guides.iter().any(|g| cursor_over_guide_line(cursor_px, g));
    if on_guide_line && !on_guide_x {
        // Guide line body — drag handle (custom resize cursor).
        return false;
    }
    let on_held = held_rects.iter().any(|r| {
        let rs = Px::new(r.rect_start.0 as i32, r.rect_start.1 as i32);
        let re = Px::new(r.rect_end.0 as i32, r.rect_end.1 as i32);
        cursor_in_held_rect(cursor_px, rs, re) || cursor_over_pill(cursor_px, rs, re)
    });
    let on_stuck = vernier_platform::placement::stuck_pill_bboxes(
        stuck_measurements,
        held_rects,
        &current_measurement_format(),
        screen_w as f64,
        screen_h as f64,
    )
    .iter()
    .any(|b| cursor_over_stuck_pill_at(cursor_px, *b));
    on_held || on_stuck || on_guide_x
}

/// Apply a live resize: re-anchor the rect's appropriate edges to
/// `cursor` based on which handle is being dragged.
fn apply_resize(
    rect: &mut HeldRect,
    op: &mut ResizeOp,
    cursor: (f64, f64),
    guides: &[Guide],
    alt_held: bool,
) {
    let initial_lo_x = op.initial_start.0.min(op.initial_end.0);
    let initial_hi_x = op.initial_start.0.max(op.initial_end.0);
    let initial_lo_y = op.initial_start.1.min(op.initial_end.1);
    let initial_hi_y = op.initial_start.1.max(op.initial_end.1);
    let dx = cursor.0 - op.initial_cursor.0;
    let dy = cursor.1 - op.initial_cursor.1;
    let mut lo_x = initial_lo_x;
    let mut hi_x = initial_hi_x;
    let mut lo_y = initial_lo_y;
    let mut hi_y = initial_hi_y;
    op.guide_locks = GuideSideLocks::default();
    use ResizeHandle::*;
    match op.handle {
        Top => lo_y += dy,
        Bottom => hi_y += dy,
        Left => lo_x += dx,
        Right => hi_x += dx,
        TopLeft => {
            lo_x += dx;
            lo_y += dy;
        }
        TopRight => {
            hi_x += dx;
            lo_y += dy;
        }
        BottomLeft => {
            lo_x += dx;
            hi_y += dy;
        }
        BottomRight => {
            hi_x += dx;
            hi_y += dy;
        }
    }
    // Snap the moving edges to nearby guides — corner handles move
    // both axes, side handles only move one. Alt disables snap.
    let mut x_guide = None;
    let mut y_guide = None;
    if !alt_held {
        match op.handle {
            Top | TopLeft | TopRight => {
                let snap = snap_y_to_guides_within_hit(lo_y, guides, SNAP_PX_DEFAULT);
                lo_y = snap.value;
                y_guide = snap.guide;
            }
            Bottom | BottomLeft | BottomRight => {
                let snap = snap_y_to_guides_within_hit(hi_y, guides, SNAP_PX_DEFAULT);
                hi_y = snap.value;
                y_guide = snap.guide;
            }
            _ => {}
        }
        match op.handle {
            Left | TopLeft | BottomLeft => {
                let snap = snap_x_to_guides_within_hit(lo_x, guides, SNAP_PX_DEFAULT);
                lo_x = snap.value;
                x_guide = snap.guide;
            }
            Right | TopRight | BottomRight => {
                let snap = snap_x_to_guides_within_hit(hi_x, guides, SNAP_PX_DEFAULT);
                hi_x = snap.value;
                x_guide = snap.guide;
            }
            _ => {}
        }
    }
    let crossed_x = lo_x > hi_x;
    let crossed_y = lo_y > hi_y;
    if crossed_x {
        std::mem::swap(&mut lo_x, &mut hi_x);
    }
    if crossed_y {
        std::mem::swap(&mut lo_y, &mut hi_y);
    }
    op.effective_handle = op.handle;
    if crossed_x {
        op.effective_handle = flip_resize_handle_x(op.effective_handle);
    }
    if crossed_y {
        op.effective_handle = flip_resize_handle_y(op.effective_handle);
    }
    // Handles are allowed to cross the opposite edge. Assign a guide
    // hit after normalization so it follows the actually moved side,
    // not the handle's original left/right or top/bottom name.
    if let Some(guide) = x_guide {
        if (guide - lo_x).abs() <= f64::EPSILON {
            op.guide_locks.left = Some(guide);
        } else {
            op.guide_locks.right = Some(guide);
        }
    }
    if let Some(guide) = y_guide {
        if (guide - lo_y).abs() <= f64::EPSILON {
            op.guide_locks.top = Some(guide);
        } else {
            op.guide_locks.bottom = Some(guide);
        }
    }
    rect.rect_start = (lo_x, lo_y);
    rect.rect_end = (hi_x, hi_y);
    // Preserve untouched fractional/soft-edge boundaries from the
    // initial rectangle. Only the actively moved sides use a logical
    // round-trip while dragging; release restores those from content
    // localization. If a handle crosses the opposite side, both bounds
    // on that axis change roles and must be re-derived.
    let derived = logical_corners_to_phys_bounds((lo_x, lo_y), (hi_x, hi_y));
    let initial = op.initial_bounds_phys;
    let moves_left = matches!(op.effective_handle, Left | TopLeft | BottomLeft);
    let moves_right = matches!(op.effective_handle, Right | TopRight | BottomRight);
    let moves_top = matches!(op.effective_handle, Top | TopLeft | TopRight);
    let moves_bottom = matches!(op.effective_handle, Bottom | BottomLeft | BottomRight);
    let left_changed = (lo_x - initial_lo_x).abs() > f64::EPSILON;
    let right_changed = (hi_x - initial_hi_x).abs() > f64::EPSILON;
    let top_changed = (lo_y - initial_lo_y).abs() > f64::EPSILON;
    let bottom_changed = (hi_y - initial_hi_y).abs() > f64::EPSILON;
    rect.bounds_phys = (
        if crossed_x || (moves_left && left_changed) {
            derived.0
        } else {
            initial.0
        },
        if crossed_y || (moves_top && top_changed) {
            derived.1
        } else {
            initial.1
        },
        if crossed_x || (moves_right && right_changed) {
            derived.2
        } else {
            initial.2
        },
        if crossed_y || (moves_bottom && bottom_changed) {
            derived.3
        } else {
            initial.3
        },
    );
}

/// True when `cursor` (logical pixels) is inside the held rectangle.
/// Excludes the rectangle's 1-px border so guides still draw when the
/// pointer sits exactly on the edge.
fn cursor_in_held_rect(cursor: Px, rect_start: Px, rect_end: Px) -> bool {
    let lo_x = rect_start.x.min(rect_end.x);
    let hi_x = rect_start.x.max(rect_end.x);
    let lo_y = rect_start.y.min(rect_end.y);
    let hi_y = rect_start.y.max(rect_end.y);
    cursor.x > lo_x && cursor.x < hi_x && cursor.y > lo_y && cursor.y < hi_y
}

/// Capture the latest screen frame and run edge detection at the
/// surface-local cursor `(x, y)`. The result is in surface coordinates
/// so the HUD can render directly.
fn detect_hud_edges(
    frame: &NativeFrame,
    surface_x: f64,
    surface_y: f64,
    tolerance: u32,
    bias: EdgeBias,
) -> Option<[Option<HudEdge>; 4]> {
    let surface_w = frame.bounds.w as f64;
    let surface_h = frame.bounds.h as f64;
    if surface_w <= 0.0 || surface_h <= 0.0 {
        return None;
    }
    // Surface (logical) px → frame (physical) px.
    let scale_x = frame.width as f64 / surface_w;
    let scale_y = frame.height as f64 / surface_h;
    let frame_cursor = Px::new(
        (surface_x * scale_x).round() as i32,
        (surface_y * scale_y).round() as i32,
    );
    let view = FrameView {
        pixels: &frame.pixels,
        width: frame.width,
        height: frame.height,
        stride: frame.stride,
    };
    let edges = detect_edges(&view, frame_cursor, Tolerance(tolerance), bias);
    Some(convert_edges_to_surface(&edges, scale_x, scale_y))
}

fn convert_edges_to_surface(edges: &EdgeQuad, scale_x: f64, scale_y: f64) -> [Option<HudEdge>; 4] {
    use vernier_core::Direction;
    let inv_x = 1.0 / scale_x;
    let inv_y = 1.0 / scale_y;
    let mut out: [Option<HudEdge>; 4] = [None; 4];
    for (slot, candidate) in out.iter_mut().zip(edges.iter()) {
        if let Some(c) = candidate {
            // `pos_phys` (MEASUREMENT): the localized edge boundary
            // from `EdgeCandidate::edge_phys` — a fractional half-pixel
            // line that *follows* the active [`EdgeBias`]. The spans
            // between two boundaries are `far - near` (no `+1`).
            //
            // `position` (DRAWING): drawn at the same boundary as
            // `pos_phys` so the green crosshair line tracks the bias —
            // pressing `E` visibly snaps the line by half the ramp
            // width on a soft edge. (Before bias was added the line
            // was inset by one pixel toward the anchor; with a
            // variable bias point that inset would lie on different
            // sides of the boundary depending on the bias, so we drop
            // it.) The perpendicular axis carries the cursor's
            // anchored draw point for the tick mark.
            let (dx, dy, axis) = match c.direction {
                Direction::Left => (1, 0, HudAxis::Left),
                Direction::Right => (-1, 0, HudAxis::Right),
                Direction::Up => (0, 1, HudAxis::Up),
                Direction::Down => (0, -1, HudAxis::Down),
            };
            let perp_x = (c.position.x + dx) as f64;
            let perp_y = (c.position.y + dy) as f64;
            let pos_phys = match c.direction {
                Direction::Left | Direction::Right => (c.edge_phys, perp_y),
                Direction::Up | Direction::Down => (perp_x, c.edge_phys),
            };
            *slot = Some(HudEdge {
                axis,
                position: (pos_phys.0 * inv_x, pos_phys.1 * inv_y),
                pos_phys,
                distance_px: c.distance.saturating_sub(1),
            });
        }
    }
    out
}

// content.held_rects is kept as &mut Vec because the function calls
// .push()/.remove() on it (creating new held rects, removing on
// close). The other two collections are mutated in place only, so
// they take slices.
#[allow(clippy::ptr_arg)]
fn handle_pointer_button(
    mode: &mut InteractionMode,
    overlay: &mut vernier_platform::OverlayHandle,
    pressed: bool,
    cursor: (f64, f64),
    frame: CaptureFrame,
    content: &mut MeasurementEdit,
    flags: PointerButtonFlags,
) -> ButtonOutcome {
    let (x, y) = cursor;
    let CaptureFrame {
        frozen_frame,
        tolerance,
        bias,
    } = frame;
    let guides: &mut [Guide] = &mut *content.guides;
    let stuck_measurements: &mut [StuckMeasurement] = &mut *content.stuck_measurements;
    let held_rects: &mut Vec<HeldRect> = &mut *content.held_rects;
    let nudge_selection: &mut Option<NudgeSelection> = &mut *content.nudge_selection;
    let drawing_start_guide_snap: &mut GuidePointSnap = &mut *content.drawing_start_guide_snap;
    let PointerButtonFlags {
        color_alternate,
        alt_held,
    } = flags;
    let fg = hud_foreground(color_alternate);
    let cursor_px = Px::new(x as i32, y as i32);
    if pressed {
        // (Stuck-measurement pill click→remove and drag→reposition
        // are handled at the main loop level — same pattern as guide
        // dragging — because they need a press/release state machine
        // that this single-call helper can't model. Guide removal and
        // drag-to-move are handled there too.)
        // Pressing on any held rect's W×H pill takes a screenshot of
        // that region. Otherwise the press starts a new measurement
        // drag — held rects accumulate, the new draw doesn't replace
        // them.
        // Pill click on a held rect → take a screenshot of that rect.
        for rect in held_rects.iter() {
            let rs = Px::new(rect.rect_start.0 as i32, rect.rect_start.1 as i32);
            let re = Px::new(rect.rect_end.0 as i32, rect.rect_end.1 as i32);
            if cursor_over_pill(cursor_px, rs, re) {
                return ButtonOutcome::ScreenshotPillClicked { rs, re };
            }
        }
        // Click inside a held rect (but NOT on its pill) → remove
        // that rect. Pill clicks were handled above.
        if let Some(idx) = held_rects.iter().position(|r| {
            let rs = Px::new(r.rect_start.0 as i32, r.rect_start.1 as i32);
            let re = Px::new(r.rect_end.0 as i32, r.rect_end.1 as i32);
            cursor_in_held_rect(cursor_px, rs, re)
        }) {
            log::info!("removing held rect at idx {idx}");
            // Drop any sticky nudge selection — the index it
            // referenced is about to disappear (or shift).
            *nudge_selection = None;
            held_rects.remove(idx);
            return ButtonOutcome::None;
        }
        if matches!(mode, InteractionMode::Hover { .. }) {
            // Snap the start corner to a nearby guide on press, mirroring
            // the end-snap on release. Without this, only the trailing
            // corner aligns mid-drag and the user has to reach back to
            // pull the leading corner onto its guide via a resize handle.
            //
            // Uses a wider threshold (SNAP_PX_START_DRAG = 30 px) than
            // mid-drag/end-of-drag: at press time the user has no
            // visual feedback yet — they're committing to a corner with
            // a single click — so a generous magnet makes "draw a box
            // around these guides" forgiving without feeling sticky
            // during the drag.
            //
            // Alt disables snap (same modifier as the release-snap).
            let (snapped_start, start_guide_snap) = if alt_held {
                (cursor_px, GuidePointSnap::default())
            } else {
                let sx = snap_x_to_guides_within_hit(x, guides, SNAP_PX_START_DRAG);
                let sy = snap_y_to_guides_within_hit(y, guides, SNAP_PX_START_DRAG);
                (
                    Px::new(sx.value.round() as i32, sy.value.round() as i32),
                    GuidePointSnap {
                        x: sx.guide,
                        y: sy.guide,
                    },
                )
            };
            *drawing_start_guide_snap = start_guide_snap;
            let snap = SnapPoint {
                pixel: snapped_start,
                cursor: cursor_px,
                edge: None,
            };
            log::info!(
                "drag started at ({},{}) (raw cursor ({},{}))",
                snapped_start.x,
                snapped_start.y,
                cursor_px.x,
                cursor_px.y
            );
            *mode = InteractionMode::Drawing {
                start: snap,
                cursor: cursor_px,
            };
            // Don't paint the rect yet — wait for the user to actually
            // move past `DRAG_THRESHOLD_PX`. A bare click should look
            // like a hover, not a 1×1 box.
            let edges = edges_for_hud(frozen_frame, x, y, tolerance, bias, guides, held_rects);
            let mut hud = Hud::hover((x, y));
            hud.foreground = fg;
            populate_hud_appearance(&mut hud, alt_held);
            hud.kind = HudKind::Hover {
                cursor: (x, y),
                edges,
            };
            hud.guides = guides.to_vec();
            hud.stuck_measurements = stuck_measurements.to_vec();
            hud.held_rects = held_rects.to_vec();
            overlay.set_hud(Some(hud));
        }
    } else if let InteractionMode::Drawing { start, .. } = mode {
        // Click-without-drag: short-circuit back to Hover.
        if !has_drag_distance(start.cursor, cursor_px) {
            log::info!("click without drag — no measurement");
            *drawing_start_guide_snap = GuidePointSnap::default();
            *mode = InteractionMode::Hover { cursor: cursor_px };
            let edges = edges_for_hud(frozen_frame, x, y, tolerance, bias, guides, held_rects);
            let mut hud = Hud::hover((x, y));
            hud.foreground = fg;
            populate_hud_appearance(&mut hud, alt_held);
            hud.kind = HudKind::Hover {
                cursor: (x, y),
                edges,
            };
            hud.guides = guides.to_vec();
            hud.stuck_measurements = stuck_measurements.to_vec();
            hud.held_rects = held_rects.to_vec();
            overlay.set_hud(Some(hud));
            return ButtonOutcome::None;
        }
        let raw_start = (start.pixel.x as f64, start.pixel.y as f64);
        // Snap the moving end of the rect to nearby guides on release
        // so the committed rect aligns with whatever guide the user
        // saw it snap to mid-drag. Alt disables snap.
        let (raw_end, end_guide_snap) = if alt_held {
            ((x, y), GuidePointSnap::default())
        } else {
            let sx = snap_x_to_guides_within_hit(x, guides, SNAP_PX_DEFAULT);
            let sy = snap_y_to_guides_within_hit(y, guides, SNAP_PX_DEFAULT);
            (
                (sx.value, sy.value),
                GuidePointSnap {
                    x: sx.guide,
                    y: sy.guide,
                },
            )
        };
        let side_locks = guide_side_locks_for_drag(
            raw_start,
            raw_end,
            std::mem::take(drawing_start_guide_snap),
            end_guide_snap,
        );
        // Content-hug first, then restore any guide-owned sides. This
        // lets unlocked sides still tighten around content while a
        // deliberate guide alignment remains exact.
        let (snapped_start, snapped_end, bounds_phys) = apply_guide_locks_to_snapped_rect(
            snap_shrink_logical_rect(frozen_frame, raw_start, raw_end, tolerance, bias),
            side_locks,
            frozen_frame,
        );
        let measurement = Measurement::new(
            SnapPoint::loose(Px::new(
                snapped_start.0.round() as i32,
                snapped_start.1.round() as i32,
            )),
            SnapPoint::loose(Px::new(
                snapped_end.0.round() as i32,
                snapped_end.1.round() as i32,
            )),
        );
        let aspect = if measurement.width() > 0 && measurement.height() > 0 {
            classify_aspect(
                measurement.width(),
                measurement.height(),
                current_settings().general.aspect_mode,
                0.02,
            )
        } else {
            None
        };
        log::info!(
            "measurement: {}×{}px (drag was {}×{}px) aspect={:?}",
            measurement.width(),
            measurement.height(),
            (raw_end.0 - raw_start.0).abs() as i32,
            (raw_end.1 - raw_start.1).abs() as i32,
            aspect,
        );
        held_rects.push(HeldRect {
            rect_start: snapped_start,
            rect_end: snapped_end,
            bounds_phys,
            camera_armed: false,
            color_alternate,
        });
        *mode = InteractionMode::Hover { cursor: cursor_px };
        let mut hud = Hud::hover((x, y));
        hud.foreground = fg;
        populate_hud_appearance(&mut hud, alt_held);
        hud.kind = HudKind::Hover {
            cursor: (x, y),
            edges: [None; 4],
        };
        hud.guides = guides.to_vec();
        hud.stuck_measurements = stuck_measurements.to_vec();
        hud.held_rects = held_rects.to_vec();
        overlay.set_hud(Some(hud));
    }
    ButtonOutcome::None
}

/// A snapped rectangle result: logical `(start, end)` corners for
/// drawing, plus physical-pixel edge boundaries `(left, top, right,
/// bottom)` for measurement.
type SnappedRect = ((f64, f64), (f64, f64), (f64, f64, f64, f64));

/// Apply [`shrink_to_content_frac`] to a rect given in surface
/// (logical) coords. Maps logical → frame coords, runs the shrink,
/// maps back.
///
/// Returns both the logical corners (for drawing) AND the fractional
/// physical-pixel edge boundaries `(left, top, right, bottom)`
/// straight from `shrink_to_content_frac` — the latter is what
/// measurement is computed from, so it never round-trips through
/// logical space and stays pixel-exact. When there's no frame to scan,
/// the physical bounds are derived from the (un-shrunk) logical
/// corners as a best effort.
fn snap_shrink_logical_rect(
    frozen_frame: Option<&vernier_platform::NativeFrame>,
    a: (f64, f64),
    b: (f64, f64),
    tolerance: u32,
    bias: EdgeBias,
) -> SnappedRect {
    let Some(frame) = frozen_frame else {
        return (a, b, logical_corners_to_phys_bounds(a, b));
    };
    let surface_w = frame.bounds.w as f64;
    let surface_h = frame.bounds.h as f64;
    if surface_w <= 0.0 || surface_h <= 0.0 {
        return (a, b, logical_corners_to_phys_bounds(a, b));
    }
    let scale_x = frame.width as f64 / surface_w;
    let scale_y = frame.height as f64 / surface_h;
    let view = FrameView {
        pixels: &frame.pixels,
        width: frame.width,
        height: frame.height,
        stride: frame.stride,
    };
    let fx0 = (a.0 * scale_x).round() as i32;
    let fy0 = (a.1 * scale_y).round() as i32;
    let fx1 = (b.0 * scale_x).round() as i32;
    let fy1 = (b.1 * scale_y).round() as i32;
    // Fractional edge boundaries `(left, top, right, bottom)`, already
    // normalized lo→hi — width is `right - left` (no `+1`).
    let (left, top, right, bottom) =
        shrink_to_content_frac(&view, fx0, fy0, fx1, fy1, Tolerance(tolerance), bias);
    let inv_x = 1.0 / scale_x;
    let inv_y = 1.0 / scale_y;
    // Drawing corners: a boundary brackets the content half a pixel
    // out, so step back to the inclusive content pixel before mapping
    // to logical space — keeps the drawn rect on the content.
    (
        ((left + 0.5) * inv_x, (top + 0.5) * inv_y),
        ((right - 0.5) * inv_x, (bottom - 0.5) * inv_y),
        (left, top, right, bottom),
    )
}

/// Best-effort physical-pixel edge boundaries from logical corners —
/// used only when no frame is available to run `shrink_to_content_frac`
/// against (and for sessions restored from disk). Rounds each corner
/// to the physical grid, then treats the corner pixels as inclusive
/// content: the left/top boundary sits at `pixel - 0.5`, the
/// right/bottom at `pixel + 0.5`, so width stays `right - left`.
fn logical_corners_to_phys_bounds(a: (f64, f64), b: (f64, f64)) -> (f64, f64, f64, f64) {
    let scale = primary_scale_factor();
    let to_phys = |v: f64| (v * scale).round();
    let (ax, bx) = (to_phys(a.0), to_phys(b.0));
    let (ay, by) = (to_phys(a.1), to_phys(b.1));
    (
        ax.min(bx) - 0.5,
        ay.min(by) - 0.5,
        ax.max(bx) + 0.5,
        ay.max(by) + 0.5,
    )
}

/// Re-apply guide-authoritative sides after content hugging. Logical
/// guide coordinates stay exact for drawing; physical bounds use the
/// same inclusive-pixel half-boundary convention as the rest of the
/// measurement pipeline, so dimensions remain pixel-exact on HiDPI.
fn apply_guide_locks_to_snapped_rect(
    snapped: SnappedRect,
    locks: GuideSideLocks,
    frame: Option<&vernier_platform::NativeFrame>,
) -> SnappedRect {
    if locks.is_empty() {
        return snapped;
    }
    let fallback_scale = primary_scale_factor();
    let (scale_x, scale_y) = frame
        .filter(|frame| frame.bounds.w > 0 && frame.bounds.h > 0)
        .map(|frame| {
            (
                frame.width as f64 / frame.bounds.w as f64,
                frame.height as f64 / frame.bounds.h as f64,
            )
        })
        .unwrap_or((fallback_scale, fallback_scale));
    apply_guide_locks_with_scale(snapped, locks, scale_x, scale_y)
}

fn apply_guide_locks_with_scale(
    snapped: SnappedRect,
    locks: GuideSideLocks,
    scale_x: f64,
    scale_y: f64,
) -> SnappedRect {
    if locks.is_empty() {
        return snapped;
    }
    let ((ax, ay), (bx, by), (mut left_phys, mut top_phys, mut right_phys, mut bottom_phys)) =
        snapped;
    let mut left = ax.min(bx);
    let mut right = ax.max(bx);
    let mut top = ay.min(by);
    let mut bottom = ay.max(by);

    if let Some(guide) = locks.left {
        left = guide;
        left_phys = (guide * scale_x).round() - 0.5;
    }
    if let Some(guide) = locks.top {
        top = guide;
        top_phys = (guide * scale_y).round() - 0.5;
    }
    if let Some(guide) = locks.right {
        right = guide;
        right_phys = (guide * scale_x).round() + 0.5;
    }
    if let Some(guide) = locks.bottom {
        bottom = guide;
        bottom_phys = (guide * scale_y).round() + 0.5;
    }

    (
        (left, top),
        (right, bottom),
        (left_phys, top_phys, right_phys, bottom_phys),
    )
}

/// Snap-shrink a held rect after a resize-release. Only the side(s)
/// the handle was dragging snap; the opposite side(s) stay where they
/// are. The bg reference for the shrink algorithm is sampled JUST
/// OUTSIDE the un-moved corner / edge — sampling the rect's own
/// top-left (the default) breaks down once the user drags the rect
/// so its top-left lands inside content.
///
/// `prev_bounds_phys` is the rect's current physical edge boundaries;
/// sides the handle did NOT move keep their value from it so the
/// measurement stays pixel-exact on the un-snapped axes. The snapped
/// sides come straight from `shrink_to_content_with_bg_frac`.
fn snap_shrink_resize(
    frozen_frame: Option<&vernier_platform::NativeFrame>,
    rect_lo: (f64, f64),
    rect_hi: (f64, f64),
    handle: ResizeHandle,
    tolerance: u32,
    bias: EdgeBias,
    prev_bounds_phys: (f64, f64, f64, f64),
) -> SnappedRect {
    let Some(frame) = frozen_frame else {
        return (rect_lo, rect_hi, prev_bounds_phys);
    };
    let surface_w = frame.bounds.w as f64;
    let surface_h = frame.bounds.h as f64;
    if surface_w <= 0.0 || surface_h <= 0.0 {
        return (rect_lo, rect_hi, prev_bounds_phys);
    }
    let scale_x = frame.width as f64 / surface_w;
    let scale_y = frame.height as f64 / surface_h;
    let view = FrameView {
        pixels: &frame.pixels,
        width: frame.width,
        height: frame.height,
        stride: frame.stride,
    };
    let fx0 = (rect_lo.0 * scale_x).round() as i32;
    let fy0 = (rect_lo.1 * scale_y).round() as i32;
    let fx1 = (rect_hi.0 * scale_x).round() as i32;
    let fy1 = (rect_hi.1 * scale_y).round() as i32;
    let pad_x = (2.0 * scale_x).round() as i32;
    let pad_y = (2.0 * scale_y).round() as i32;
    let mid_fx = (fx0 + fx1) / 2;
    let mid_fy = (fy0 + fy1) / 2;
    use ResizeHandle::*;
    let (bg_x, bg_y) = match handle {
        TopLeft => (fx1 + pad_x, fy1 + pad_y),
        TopRight => (fx0 - pad_x, fy1 + pad_y),
        BottomLeft => (fx1 + pad_x, fy0 - pad_y),
        BottomRight => (fx0 - pad_x, fy0 - pad_y),
        Top => (mid_fx, fy1 + pad_y),
        Bottom => (mid_fx, fy0 - pad_y),
        Left => (fx1 + pad_x, mid_fy),
        Right => (fx0 - pad_x, mid_fy),
    };
    // Fractional edge boundaries `(left, top, right, bottom)`, already
    // normalized lo→hi.
    let (fl, ft, fr, fb) = shrink_to_content_with_bg_frac(
        &view,
        fx0,
        fy0,
        fx1,
        fy1,
        Px::new(bg_x, bg_y),
        Tolerance(tolerance),
        bias,
    );
    let inv_x = 1.0 / scale_x;
    let inv_y = 1.0 / scale_y;
    let (prev_left, prev_top, prev_right, prev_bot) = prev_bounds_phys;
    let snaps_left = matches!(handle, Left | TopLeft | BottomLeft);
    let snaps_right = matches!(handle, Right | TopRight | BottomRight);
    let snaps_top = matches!(handle, Top | TopLeft | TopRight);
    let snaps_bot = matches!(handle, Bottom | BottomLeft | BottomRight);
    // Drawing corners step the half-pixel boundary back to the
    // inclusive content pixel before mapping to logical space.
    let snapped_lo_x = if snaps_left {
        (fl + 0.5) * inv_x
    } else {
        rect_lo.0
    };
    let snapped_hi_x = if snaps_right {
        (fr - 0.5) * inv_x
    } else {
        rect_hi.0
    };
    let snapped_lo_y = if snaps_top {
        (ft + 0.5) * inv_y
    } else {
        rect_lo.1
    };
    let snapped_hi_y = if snaps_bot {
        (fb - 0.5) * inv_y
    } else {
        rect_hi.1
    };
    // Snapped sides take the localized boundary from the shrink;
    // un-snapped sides keep their previous physical bound untouched.
    let bounds_phys = (
        if snaps_left { fl } else { prev_left },
        if snaps_top { ft } else { prev_top },
        if snaps_right { fr } else { prev_right },
        if snaps_bot { fb } else { prev_bot },
    );
    (
        (snapped_lo_x, snapped_lo_y),
        (snapped_hi_x, snapped_hi_y),
        bounds_phys,
    )
}

fn format_edges(frame: &Frame, x: i32, y: i32, tolerance: u32, bias: EdgeBias) -> String {
    let view = match FrameView::packed(&frame.pixels, frame.width, frame.height) {
        Some(v) => v,
        None => {
            return format!(
                "error: frame buffer {} bytes is shorter than {}x{}*4\n",
                frame.pixels.len(),
                frame.width,
                frame.height
            );
        }
    };
    let edges = detect_edges(&view, Px::new(x, y), Tolerance(tolerance), bias);
    let mut out = String::new();
    out.push_str(&format!(
        "frame: {}x{} cursor: ({},{}) tolerance: {} bias: {:?}\n",
        frame.width, frame.height, x, y, tolerance, bias
    ));
    let labels = ["Left  ", "Right ", "Up    ", "Down  "];
    for (slot, label) in edges.iter().zip(labels.iter()) {
        match slot {
            // `pos`/`dist` mark the first over-tolerance pixel;
            // `edge_phys` is the localized edge (the soft-edge
            // midpoint) — the fractional coordinate measurements use.
            Some(c) => out.push_str(&format!(
                "  {label} dist={:4}px pos=({:5},{:5}) edge_phys={:9.3} Δ={:3} edge=#{:02x}{:02x}{:02x}\n",
                c.distance,
                c.position.x,
                c.position.y,
                c.edge_phys,
                c.strength,
                c.edge_color.r,
                c.edge_color.g,
                c.edge_color.b,
            )),
            None => out.push_str(&format!("  {label} no edge before frame boundary\n")),
        }
    }
    out
}

fn save_frame_png(path: &Path, frame: &Frame) -> Result<()> {
    let img = image::RgbaImage::from_raw(frame.width, frame.height, frame.pixels.clone())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "frame pixel buffer size {} doesn't match {}x{}*4",
                frame.pixels.len(),
                frame.width,
                frame.height
            )
        })?;
    img.save(path)
        .with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

/// Pipe `text` into `wl-copy`. Used by the Enter-to-copy-dimensions
/// path; the screenshot capture has its own image-mode call.
/// Best-effort shutter-sound playback. Spawns a detached process so
/// the daemon's main loop doesn't block while the audio plays.
/// Tries canberra-gtk-play (with the standard `screen-capture`
/// theme name) first, falls back to paplay against the freedesktop
/// sound file. Silent if neither is installed.
fn play_shutter_sound() {
    std::thread::spawn(|| {
        for cmd in ["canberra-gtk-play", "paplay"] {
            let mut c = std::process::Command::new(cmd);
            if cmd == "canberra-gtk-play" {
                c.args(["-i", "screen-capture"]);
            } else {
                c.arg("/usr/share/sounds/freedesktop/stereo/screen-capture.oga");
            }
            if c.spawn().is_ok() {
                break;
            }
        }
    });
}

fn write_clipboard_text(text: &str) -> Result<()> {
    use std::io::Write;
    let mut child = std::process::Command::new("wl-copy")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .context("spawn wl-copy")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(text.as_bytes())
            .context("write to wl-copy stdin")?;
    }
    child.wait().context("wait wl-copy")?;
    Ok(())
}

/// Expand a leading `~` or `~/...` in a path against `$HOME`.
/// Settings persist whatever the user typed; this is the convenient
/// runtime equivalent.
fn expand_user_path(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix("~/") {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
        return PathBuf::from(home).join(rest);
    }
    if s == "~" {
        return PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()));
    }
    p.to_path_buf()
}

/// Where the last-session snapshot lives (held rects + guides +
/// stuck axis measurements). Restored on Capital R.
fn session_path() -> std::path::PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    let dir = std::path::PathBuf::from(&home).join(".local/share/vernier");
    let _ = std::fs::create_dir_all(&dir);
    dir.join("last-session.txt")
}

/// Save the current persistent state to disk in a human-readable
/// line-based format. Best-effort — failures are logged, not fatal.
fn save_session(
    rects: &[HeldRect],
    guides: &[Guide],
    stuck_measurements: &[StuckMeasurement],
) -> std::io::Result<()> {
    let path = session_path();
    let mut s = String::new();
    s.push_str("# vernier session v1\n");
    for r in rects {
        // v3 rect line: logical corners, color-alt flag, then the four
        // physical-pixel edge boundaries so a restored measurement is
        // pixel-exact. The boundaries are written with a forced decimal
        // (`{:.4}`) so a reader can tell them apart from legacy v3
        // saves, which stored integer inclusive content pixels. Older
        // readers stop at the 6-token form and recompute from corners.
        s.push_str(&format!(
            "rect {} {} {} {} {} {:.4} {:.4} {:.4} {:.4}\n",
            r.rect_start.0,
            r.rect_start.1,
            r.rect_end.0,
            r.rect_end.1,
            r.color_alternate as u8,
            r.bounds_phys.0,
            r.bounds_phys.1,
            r.bounds_phys.2,
            r.bounds_phys.3,
        ));
    }
    for g in guides {
        let axis = match g.axis {
            GuideAxis::Horizontal => "h",
            GuideAxis::Vertical => "v",
        };
        s.push_str(&format!(
            "guide {axis} {} {}\n",
            g.position, g.color_alternate as u8
        ));
    }
    for m in stuck_measurements {
        let axis = match m.axis {
            GuideAxis::Horizontal => "h",
            GuideAxis::Vertical => "v",
        };
        // v4 stuck line: trailing `len_phys` so the frozen pixel
        // value survives a round-trip exactly. Written with a forced
        // decimal (`{:.4}`) so a reader can tell it apart from legacy
        // v4 saves, which stored an integer length. Older readers stop
        // at the 8-token form and recompute length from start/end.
        s.push_str(&format!(
            "stuck {axis} {} {} {} {} {} {} {:.4}\n",
            m.at,
            m.start,
            m.end,
            m.pill_offset.0,
            m.pill_offset.1,
            m.color_alternate as u8,
            m.len_phys,
        ));
    }
    std::fs::write(&path, s)
}

/// Best-effort physical length for a stuck measurement restored from a
/// pre-pixel-perfect session — the logical span scaled to physical
/// pixels. Newer saves carry an exact `len_phys` and skip this.
fn legacy_len_phys(start: f64, end: f64) -> f64 {
    ((end - start).abs() * primary_scale_factor()).round()
}

/// Load whatever was last saved. Returns empty vecs if no session
/// file exists or it can't be parsed.
fn load_session() -> Option<(Vec<HeldRect>, Vec<Guide>, Vec<StuckMeasurement>)> {
    let path = session_path();
    let s = std::fs::read_to_string(&path).ok()?;
    let mut rects = Vec::new();
    let mut guides = Vec::new();
    let mut stuck = Vec::new();
    for line in s.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        match parts.as_slice() {
            ["rect", a, b, c, d] => {
                if let (Ok(ax), Ok(ay), Ok(bx), Ok(by)) = (
                    a.parse::<f64>(),
                    b.parse::<f64>(),
                    c.parse::<f64>(),
                    d.parse::<f64>(),
                ) {
                    rects.push(HeldRect {
                        rect_start: (ax, ay),
                        rect_end: (bx, by),
                        // Pre-pixel-perfect save: no physical bounds
                        // stored — recompute from the logical corners.
                        bounds_phys: logical_corners_to_phys_bounds((ax, ay), (bx, by)),
                        camera_armed: false,
                        color_alternate: false,
                    });
                }
            }
            // v2 rect line: trailing color-alt flag (0 / 1). Pre-v0.1.5
            // saves drop through to the 5-token arm above.
            ["rect", a, b, c, d, alt] => {
                if let (Ok(ax), Ok(ay), Ok(bx), Ok(by), Ok(alt)) = (
                    a.parse::<f64>(),
                    b.parse::<f64>(),
                    c.parse::<f64>(),
                    d.parse::<f64>(),
                    alt.parse::<u8>(),
                ) {
                    rects.push(HeldRect {
                        rect_start: (ax, ay),
                        rect_end: (bx, by),
                        bounds_phys: logical_corners_to_phys_bounds((ax, ay), (bx, by)),
                        camera_armed: false,
                        color_alternate: alt != 0,
                    });
                }
            }
            // v3 rect line: color-alt flag + four physical-pixel
            // bounds (left, top, right, bottom) for pixel-exact
            // restore. New saves store fractional edge boundaries
            // (always with a decimal point); legacy v3 saves stored
            // integer inclusive content pixels — convert those to the
            // half-pixel boundaries the boundary model expects.
            ["rect", a, b, c, d, alt, pl, pt, pr, pb] => {
                if let (Ok(ax), Ok(ay), Ok(bx), Ok(by), Ok(alt)) = (
                    a.parse::<f64>(),
                    b.parse::<f64>(),
                    c.parse::<f64>(),
                    d.parse::<f64>(),
                    alt.parse::<u8>(),
                ) {
                    let bounds = if [pl, pt, pr, pb].iter().any(|t| t.contains('.')) {
                        match (
                            pl.parse::<f64>(),
                            pt.parse::<f64>(),
                            pr.parse::<f64>(),
                            pb.parse::<f64>(),
                        ) {
                            (Ok(l), Ok(t), Ok(r), Ok(bo)) => (l, t, r, bo),
                            _ => continue,
                        }
                    } else {
                        match (
                            pl.parse::<i32>(),
                            pt.parse::<i32>(),
                            pr.parse::<i32>(),
                            pb.parse::<i32>(),
                        ) {
                            (Ok(l), Ok(t), Ok(r), Ok(bo)) => (
                                l as f64 - 0.5,
                                t as f64 - 0.5,
                                r as f64 + 0.5,
                                bo as f64 + 0.5,
                            ),
                            _ => continue,
                        }
                    };
                    rects.push(HeldRect {
                        rect_start: (ax, ay),
                        rect_end: (bx, by),
                        bounds_phys: bounds,
                        camera_armed: false,
                        color_alternate: alt != 0,
                    });
                }
            }
            ["guide", "h", pos] => {
                if let Ok(p) = pos.parse() {
                    guides.push(Guide {
                        axis: GuideAxis::Horizontal,
                        position: p,
                        color_alternate: false,
                        hovered: false,
                    });
                }
            }
            ["guide", "v", pos] => {
                if let Ok(p) = pos.parse() {
                    guides.push(Guide {
                        axis: GuideAxis::Vertical,
                        position: p,
                        color_alternate: false,
                        hovered: false,
                    });
                }
            }
            // v2 guide line: trailing color-alt flag.
            ["guide", ax_s, pos, alt] => {
                let ax = match *ax_s {
                    "h" => GuideAxis::Horizontal,
                    "v" => GuideAxis::Vertical,
                    _ => continue,
                };
                if let (Ok(p), Ok(alt)) = (pos.parse::<i32>(), alt.parse::<u8>()) {
                    guides.push(Guide {
                        axis: ax,
                        position: p,
                        color_alternate: alt != 0,
                        hovered: false,
                    });
                }
            }
            ["stuck", axis, at, start, end] => {
                let ax = match *axis {
                    "h" => GuideAxis::Horizontal,
                    "v" => GuideAxis::Vertical,
                    _ => continue,
                };
                if let (Ok(at), Ok(start), Ok(end)) =
                    (at.parse::<f64>(), start.parse::<f64>(), end.parse::<f64>())
                {
                    stuck.push(StuckMeasurement {
                        axis: ax,
                        at,
                        start,
                        end,
                        // Pre-pixel-perfect save: derive a physical
                        // length from the logical span.
                        len_phys: legacy_len_phys(start, end),
                        pill_offset: (0.0, 0.0),
                        color_alternate: false,
                        hovered: false,
                    });
                }
            }
            // v2 stuck-line format: extra pill_offset (ox, oy) at end.
            // Pre-v0.1.5 sessions don't have these — they fall through
            // to the 5-token arm above with a default (0, 0) offset.
            ["stuck", axis, at, start, end, ox, oy] => {
                let ax = match *axis {
                    "h" => GuideAxis::Horizontal,
                    "v" => GuideAxis::Vertical,
                    _ => continue,
                };
                if let (Ok(at), Ok(start), Ok(end), Ok(ox), Ok(oy)) = (
                    at.parse::<f64>(),
                    start.parse::<f64>(),
                    end.parse::<f64>(),
                    ox.parse::<f64>(),
                    oy.parse::<f64>(),
                ) {
                    stuck.push(StuckMeasurement {
                        axis: ax,
                        at,
                        start,
                        end,
                        len_phys: legacy_len_phys(start, end),
                        pill_offset: (ox, oy),
                        color_alternate: false,
                        hovered: false,
                    });
                }
            }
            // v3 stuck-line format: pill_offset + color-alt flag.
            ["stuck", axis, at, start, end, ox, oy, alt] => {
                let ax = match *axis {
                    "h" => GuideAxis::Horizontal,
                    "v" => GuideAxis::Vertical,
                    _ => continue,
                };
                if let (Ok(at), Ok(start), Ok(end), Ok(ox), Ok(oy), Ok(alt)) = (
                    at.parse::<f64>(),
                    start.parse::<f64>(),
                    end.parse::<f64>(),
                    ox.parse::<f64>(),
                    oy.parse::<f64>(),
                    alt.parse::<u8>(),
                ) {
                    stuck.push(StuckMeasurement {
                        axis: ax,
                        at,
                        start,
                        end,
                        len_phys: legacy_len_phys(start, end),
                        pill_offset: (ox, oy),
                        color_alternate: alt != 0,
                        hovered: false,
                    });
                }
            }
            // v4 stuck-line format: trailing exact physical length.
            // New saves write it fractional (with a decimal point);
            // legacy v4 saves wrote an integer — same units (a span),
            // so just widen it.
            ["stuck", axis, at, start, end, ox, oy, alt, len] => {
                let ax = match *axis {
                    "h" => GuideAxis::Horizontal,
                    "v" => GuideAxis::Vertical,
                    _ => continue,
                };
                if let (Ok(at), Ok(start), Ok(end), Ok(ox), Ok(oy), Ok(alt)) = (
                    at.parse::<f64>(),
                    start.parse::<f64>(),
                    end.parse::<f64>(),
                    ox.parse::<f64>(),
                    oy.parse::<f64>(),
                    alt.parse::<u8>(),
                ) {
                    let len_phys = if len.contains('.') {
                        match len.parse::<f64>() {
                            Ok(v) => v,
                            Err(_) => continue,
                        }
                    } else {
                        match len.parse::<i32>() {
                            Ok(v) => v as f64,
                            Err(_) => continue,
                        }
                    };
                    stuck.push(StuckMeasurement {
                        axis: ax,
                        at,
                        start,
                        end,
                        len_phys,
                        pill_offset: (ox, oy),
                        color_alternate: alt != 0,
                        hovered: false,
                    });
                }
            }
            _ => {
                log::warn!("session: skipping unparsable line `{line}`");
            }
        }
    }
    Some((rects, guides, stuck))
}

fn pictures_dir() -> std::path::PathBuf {
    if let Ok(d) = std::env::var("OMARCHY_SCREENSHOT_DIR") {
        return std::path::PathBuf::from(d);
    }
    if let Ok(d) = std::env::var("XDG_PICTURES_DIR") {
        return std::path::PathBuf::from(d);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    std::path::PathBuf::from(home).join("Pictures")
}

fn current_timestamp() -> String {
    std::process::Command::new("date")
        .arg("+%Y-%m-%d_%H-%M-%S")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
                .to_string()
        })
}

fn ipc_socket_path() -> Result<PathBuf> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    Ok(runtime_dir.join("vernier.sock"))
}

/// Lockfile path used to enforce single-instance for the prefs
/// window. A `UnixListener` bound here proves ownership; the OS
/// releases the bind when the prefs process exits.
fn prefs_lock_path() -> Result<PathBuf> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    Ok(runtime_dir.join("vernier.prefs.lock"))
}

/// Try to claim the prefs singleton lock. Returns `Some(listener)`
/// when this process is the sole prefs window — keep it alive for
/// the lifetime of the prefs UI. Returns `None` when another
/// prefs is already running (a connect to the lock socket
/// succeeds), in which case the caller should focus the existing
/// window and exit.
fn acquire_prefs_singleton_lock(path: &Path) -> Option<std::os::unix::net::UnixListener> {
    if std::os::unix::net::UnixStream::connect(path).is_ok() {
        return None;
    }
    let _ = std::fs::remove_file(path);
    std::os::unix::net::UnixListener::bind(path).ok()
}

/// Race-free daemon singleton via `flock(LOCK_EX|LOCK_NB)`. The lock
/// is released by the kernel when the returned `File`'s last fd is
/// closed — so it survives panics and clean exits, and is reclaimable
/// even after a SIGKILL. Holding this before any portal work prevents
/// two racing daemons from each prompting xdph for screencast consent.
fn acquire_daemon_singleton_lock() -> Result<Option<std::fs::File>> {
    use std::os::fd::AsRawFd;
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let lock_path = runtime_dir.join("vernier.daemon.lock");
    let f = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("open daemon lock at {}", lock_path.display()))?;
    let r = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if r == 0 {
        return Ok(Some(f));
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::EWOULDBLOCK) => Ok(None),
        _ => Err(anyhow::anyhow!("flock {}: {err}", lock_path.display())),
    }
}

/// Block SIGTERM/SIGINT for the calling thread so freshly-spawned
/// threads inherit the block. A dedicated `vernier-signal` thread
/// (see `spawn_signal_quit_thread`) then accepts these signals via
/// `sigwait` and converts them into `IpcCmd::Quit`. Without this,
/// SIGTERM would default-kill the daemon mid-screencast — xdg-desktop-
/// portal never gets to flush the restore token to its GVariant DB,
/// and the next launch re-prompts the user.
fn block_quit_signals() -> Result<()> {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        if libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) != 0 {
            return Err(anyhow::anyhow!(
                "pthread_sigmask: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
    Ok(())
}

/// Spawn the signal-handler thread that turns SIGTERM/SIGINT into a
/// graceful `IpcCmd::Quit` on the main event channel. Must be called
/// after `block_quit_signals` so this thread is the only one that
/// receives the signals.
fn spawn_signal_quit_thread(combined_tx: std::sync::mpsc::Sender<MainEvent>) -> Result<()> {
    std::thread::Builder::new()
        .name("vernier-signal".into())
        .spawn(move || {
            let mut sig: libc::c_int = 0;
            unsafe {
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::sigaddset(&mut set, libc::SIGTERM);
                libc::sigaddset(&mut set, libc::SIGINT);
                let _ = libc::sigwait(&set, &mut sig);
            }
            log::info!("received signal {sig}; shutting down cleanly");
            let _ = combined_tx.send(MainEvent::Ipc(IpcCmd::Quit));
        })
        .map(|_| ())
        .map_err(|e| anyhow::anyhow!("spawn signal thread: {e}"))
}
