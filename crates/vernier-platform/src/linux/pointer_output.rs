//! Which output the pointer is on, asked of the compositor.
//!
//! Wayland tells a client where the pointer is only while it is over one of
//! the client's own surfaces, and Vernier's overlay is hidden until a
//! measurement starts. So the question goes to the compositor's control
//! socket instead. A compositor without one that is known here gets no
//! answer, and the caller keeps the output it is already using.

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::{MonitorId, MonitorInfo};

/// Bound on one compositor query. Starting a measurement waits on this, so a
/// control socket that has stopped answering must not hold it up for long.
const QUERY_TIMEOUT: Duration = Duration::from_millis(400);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Compositor {
    Hyprland,
    Niri,
    Sway,
}

fn detect(env: impl Fn(&str) -> Option<String>) -> Option<Compositor> {
    let set = |key: &str| env(key).is_some_and(|value| !value.is_empty());
    if set("HYPRLAND_INSTANCE_SIGNATURE") {
        Some(Compositor::Hyprland)
    } else if set("NIRI_SOCKET") {
        Some(Compositor::Niri)
    } else if set("SWAYSOCK") {
        Some(Compositor::Sway)
    } else {
        None
    }
}

/// The monitor the pointer is on, or `None` when the compositor cannot be
/// asked or gives no usable answer.
pub(crate) fn pointer_monitor(monitors: &[MonitorInfo]) -> Option<MonitorId> {
    // With one output there is nothing to choose, so start no process.
    if monitors.len() < 2 {
        return None;
    }
    match detect(|key| std::env::var(key).ok())? {
        Compositor::Hyprland => {
            // The pointer's own position is exact. The focused output is
            // the fallback: it follows the pointer in Hyprland's defaults.
            run("hyprctl", &["-j", "cursorpos"])
                .and_then(|reply| cursor_position(&reply))
                .and_then(|(x, y)| monitor_at(monitors, x, y))
                .or_else(|| {
                    run("hyprctl", &["-j", "monitors"])
                        .and_then(|reply| focused_output_name(&reply))
                        .and_then(|name| monitor_named(monitors, &name))
                })
        }
        // Neither reports a pointer position, so the focused output is the
        // closest answer either can give.
        Compositor::Niri => run("niri", &["msg", "--json", "focused-output"])
            .and_then(|reply| niri_focused_output_name(&reply))
            .and_then(|name| monitor_named(monitors, &name)),
        Compositor::Sway => run("swaymsg", &["-r", "-t", "get_outputs"])
            .and_then(|reply| focused_output_name(&reply))
            .and_then(|name| monitor_named(monitors, &name)),
    }
}

/// Run a query and return what it printed, or `None` if it failed, could not
/// be started, or outlived [`QUERY_TIMEOUT`].
fn run(program: &str, args: &[&str]) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + QUERY_TIMEOUT;
    // Read on another thread: a reply larger than the pipe's buffer would
    // otherwise block the child while this thread waits for it to exit.
    let mut stdout = child.stdout.take()?;
    let (reply_tx, reply_rx) = mpsc::channel();
    thread::spawn(move || {
        let mut reply = String::new();
        let complete = stdout.read_to_string(&mut reply).is_ok();
        let _ = reply_tx.send(complete.then_some(reply));
    });
    let reply = reply_rx.recv_timeout(QUERY_TIMEOUT).ok().flatten();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return reply.filter(|_| status.success()),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(2)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// `hyprctl -j cursorpos`: `{"x": 1664, "y": 440}`, in layout coordinates.
fn cursor_position(reply: &str) -> Option<(i64, i64)> {
    let value: Value = serde_json::from_str(reply).ok()?;
    Some((coordinate(&value["x"])?, coordinate(&value["y"])?))
}

fn coordinate(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_f64().map(|v| v.floor() as i64))
}

/// The `name` of the entry marked `"focused": true` in a list of outputs.
/// Both `hyprctl -j monitors` and `swaymsg -r -t get_outputs` print one.
fn focused_output_name(reply: &str) -> Option<String> {
    let value: Value = serde_json::from_str(reply).ok()?;
    value
        .as_array()?
        .iter()
        .find(|output| output["focused"].as_bool() == Some(true))
        .and_then(|output| output["name"].as_str())
        .map(str::to_owned)
}

/// `niri msg --json focused-output`: the output object itself, or `null`
/// when no output has focus. The socket's own reply wraps the same object
/// as `{"Ok": {"FocusedOutput": {...}}}`, so accept that form as well.
fn niri_focused_output_name(reply: &str) -> Option<String> {
    let value: Value = serde_json::from_str(reply).ok()?;
    let output = match value.get("Ok").and_then(|ok| ok.get("FocusedOutput")) {
        Some(wrapped) => wrapped,
        None => &value,
    };
    output["name"].as_str().map(str::to_owned)
}

/// The monitor whose layout rectangle holds the point.
fn monitor_at(monitors: &[MonitorInfo], x: i64, y: i64) -> Option<MonitorId> {
    monitors
        .iter()
        .find(|monitor| {
            let left = i64::from(monitor.bounds.x);
            let top = i64::from(monitor.bounds.y);
            let right = left + i64::from(monitor.bounds.w);
            let bottom = top + i64::from(monitor.bounds.h);
            (left..right).contains(&x) && (top..bottom).contains(&y)
        })
        .map(|monitor| monitor.id)
}

fn monitor_named(monitors: &[MonitorInfo], name: &str) -> Option<MonitorId> {
    monitors
        .iter()
        .find(|monitor| monitor.name == name)
        .map(|monitor| monitor.id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Rect;

    fn monitor(id: u64, name: &str, bounds: Rect) -> MonitorInfo {
        MonitorInfo {
            id: MonitorId(id),
            name: name.to_owned(),
            bounds,
            scale_factor: 2.0,
            is_primary: id == 1,
        }
    }

    /// A wide main display with a short strip below it, offset to the right.
    fn two_monitors() -> Vec<MonitorInfo> {
        vec![
            monitor(1, "DP-5", Rect::new(0, 0, 3072, 1728)),
            monitor(2, "DP-6", Rect::new(836, 1728, 1280, 360)),
        ]
    }

    #[test]
    fn compositor_is_recognised_by_its_environment() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |key: &str| {
                pairs
                    .iter()
                    .find(|(name, _)| *name == key)
                    .map(|(_, value)| (*value).to_owned())
            }
        };
        assert_eq!(
            detect(env(&[("HYPRLAND_INSTANCE_SIGNATURE", "abc")])),
            Some(Compositor::Hyprland)
        );
        assert_eq!(
            detect(env(&[("NIRI_SOCKET", "/run/niri.sock")])),
            Some(Compositor::Niri)
        );
        assert_eq!(
            detect(env(&[("SWAYSOCK", "/run/sway.sock")])),
            Some(Compositor::Sway)
        );
        assert_eq!(detect(env(&[("SWAYSOCK", "")])), None);
        assert_eq!(detect(env(&[])), None);
    }

    #[test]
    fn pointer_position_picks_the_monitor_under_it() {
        let monitors = two_monitors();
        assert_eq!(monitor_at(&monitors, 1664, 440), Some(MonitorId(1)));
        assert_eq!(monitor_at(&monitors, 1000, 1800), Some(MonitorId(2)));
        // Edges: the first pixel of each belongs to it, the first past it
        // does not.
        assert_eq!(monitor_at(&monitors, 0, 0), Some(MonitorId(1)));
        assert_eq!(monitor_at(&monitors, 3071, 1727), Some(MonitorId(1)));
        assert_eq!(monitor_at(&monitors, 836, 1728), Some(MonitorId(2)));
        assert_eq!(monitor_at(&monitors, 2115, 2087), Some(MonitorId(2)));
        assert_eq!(monitor_at(&monitors, 2116, 1800), None);
        // Below the main display but left of the strip: on no monitor.
        assert_eq!(monitor_at(&monitors, 100, 1800), None);
        assert_eq!(monitor_at(&monitors, -1, 0), None);
    }

    #[test]
    fn hyprland_cursor_reply_is_read() {
        assert_eq!(
            cursor_position(r#"{"x": 1664, "y": 440}"#),
            Some((1664, 440))
        );
        assert_eq!(cursor_position(r#"{"x":-12,"y":3}"#), Some((-12, 3)));
        assert_eq!(cursor_position(r#"{"x": 10.7, "y": 2.2}"#), Some((10, 2)));
        assert_eq!(cursor_position(r#"{"x": 10}"#), None);
        assert_eq!(cursor_position("1664, 440"), None);
        assert_eq!(cursor_position(""), None);
    }

    #[test]
    fn focused_output_is_read_from_hyprland_and_sway_lists() {
        let hyprland = r#"[{"id":0,"name":"DP-5","focused":false},
                           {"id":1,"name":"DP-6","focused":true}]"#;
        assert_eq!(focused_output_name(hyprland).as_deref(), Some("DP-6"));
        let sway = r#"[{"name":"HEADLESS-1","active":true,"focused":true,"modes":[]},
                       {"name":"HEADLESS-2","active":true,"focused":false,"modes":[]}]"#;
        assert_eq!(focused_output_name(sway).as_deref(), Some("HEADLESS-1"));
        assert_eq!(
            focused_output_name(r#"[{"name":"DP-5","focused":false}]"#),
            None
        );
        assert_eq!(
            focused_output_name(r#"{"name":"DP-5","focused":true}"#),
            None
        );
        assert_eq!(focused_output_name("not json"), None);
    }

    #[test]
    fn niri_focused_output_is_read_in_both_forms() {
        let plain = r#"{"name":"DP-2","make":"Dell","logical":{"x":0,"y":0}}"#;
        assert_eq!(niri_focused_output_name(plain).as_deref(), Some("DP-2"));
        let wrapped = r#"{"Ok":{"FocusedOutput":{"name":"eDP-1"}}}"#;
        assert_eq!(niri_focused_output_name(wrapped).as_deref(), Some("eDP-1"));
        assert_eq!(niri_focused_output_name("null"), None);
        assert_eq!(
            niri_focused_output_name(r#"{"Ok":{"FocusedOutput":null}}"#),
            None
        );
    }

    #[test]
    fn output_names_map_to_monitors() {
        let monitors = two_monitors();
        assert_eq!(monitor_named(&monitors, "DP-6"), Some(MonitorId(2)));
        assert_eq!(monitor_named(&monitors, "HDMI-A-1"), None);
    }

    #[test]
    fn a_single_monitor_is_never_queried() {
        let one = vec![monitor(1, "DP-5", Rect::new(0, 0, 3072, 1728))];
        assert_eq!(pointer_monitor(&one), None);
        assert_eq!(pointer_monitor(&[]), None);
    }
}
