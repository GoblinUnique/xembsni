//! [`TrayControl`]: injects pointer interactions into embedded icon windows.
//!
//! This runs on its own X11 connection so it can be used from async tasks
//! (the SNI side) without touching the blocking host event loop. Interactions
//! are delivered as synthetic `ButtonPress`/`ButtonRelease` events sent
//! to the listening icon widget. Pointer warping for menu placement is best-effort.

use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use tracing::debug;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ButtonPressEvent, ClientMessageEvent, ConfigureWindowAux, ConnectionExt as _,
    EventMask, MapState, StackMode,
};
use x11rb::rust_connection::RustConnection;

use crate::{IconId, Result};

/// X11 button numbers.
const BUTTON_LEFT: u8 = 1;
const BUTTON_MIDDLE: u8 = 2;
const BUTTON_RIGHT: u8 = 3;
const BUTTON_SCROLL_UP: u8 = 4;
const BUTTON_SCROLL_DOWN: u8 = 5;
const BUTTON_SCROLL_LEFT: u8 = 6;
const BUTTON_SCROLL_RIGHT: u8 = 7;

/// Win32 window style flag for child windows (never a top-level main window).
const WS_CHILD: u32 = 0x4000_0000;
/// Win32 window style flag for visible windows.
const WS_VISIBLE: u32 = 0x1000_0000;
/// Standard SNI/Qt scroll wheel notch in 1/8th-degree units (15° = 120).
const SCROLL_WHEEL_STEP: u32 = 120;
/// Grace period to let Wine map its own window before falling back to `MapWindow`.
const ACTIVATE_MAP_TIMEOUT: Duration = Duration::from_millis(120);
const ACTIVATE_POLL_INTERVAL: Duration = Duration::from_millis(20);
/// Internal Wine helper windows that should never be treated as app main windows.
const WINE_HELPERS: [&str; 2] = ["Default IME", "MSCTFIME UI"];

/// Where to put an app's menu when the SNI host sends no interaction
/// coordinates (Quickshell's `Activate(0, 0)`, for one): the icon is parked in
/// that corner of the screen for the click, so the menu opens there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MenuAnchor {
    #[default]
    TopRight,
    TopLeft,
    BottomRight,
    BottomLeft,
}

impl std::str::FromStr for MenuAnchor {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            "top-right" => Ok(Self::TopRight),
            "top-left" => Ok(Self::TopLeft),
            "bottom-right" => Ok(Self::BottomRight),
            "bottom-left" => Ok(Self::BottomLeft),
            other => Err(format!(
                "unknown menu anchor: {other} (expected top-right, top-left, bottom-right or bottom-left)"
            )),
        }
    }
}

/// A cheaply-cloneable handle for delivering interactions to embedded icons.
#[derive(Clone)]
pub struct TrayControl {
    conn: Arc<RustConnection>,
    root: u32,
    screen_size: (u16, u16),
    /// `_NET_WORKAREA`: the screen minus panels, published by EWMH-aware WMs
    /// (Hyprland's Xwayland does, with the bar's strip excluded).
    workarea_atom: u32,
    current_desktop_atom: u32,
    active_window_atom: u32,
    wm_state_atom: u32,
    wm_pid_atom: u32,
    wine_hwnd_style_atom: u32,
    window_type_atom: u32,
    popup_types: [u32; 3],
    net_wm_name_atom: u32,
    utf8_string_atom: u32,
    menu_anchor: MenuAnchor,
}

impl std::fmt::Debug for TrayControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrayControl").finish_non_exhaustive()
    }
}

impl TrayControl {
    /// Open a fresh connection to the same display for injecting events.
    pub fn connect() -> Result<Self> {
        let (conn, screen_num) = x11rb::connect(None)?;
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let screen_size = (screen.width_in_pixels, screen.height_in_pixels);
        let workarea_atom = conn.intern_atom(false, b"_NET_WORKAREA")?.reply()?.atom;
        let current_desktop_atom = conn
            .intern_atom(false, b"_NET_CURRENT_DESKTOP")?
            .reply()?
            .atom;
        let active_window_atom = conn
            .intern_atom(false, b"_NET_ACTIVE_WINDOW")?
            .reply()?
            .atom;
        let wm_state_atom = conn.intern_atom(false, b"WM_STATE")?.reply()?.atom;
        let wm_pid_atom = conn.intern_atom(false, b"_NET_WM_PID")?.reply()?.atom;
        let wine_hwnd_style_atom = conn
            .intern_atom(false, b"_WINE_HWND_STYLE")?
            .reply()?
            .atom;
        let window_type_atom = conn
            .intern_atom(false, b"_NET_WM_WINDOW_TYPE")?
            .reply()?
            .atom;
        let popup_types = [
            conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_POPUP_MENU")?
                .reply()?
                .atom,
            conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_TOOLTIP")?
                .reply()?
                .atom,
            conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_COMBO")?
                .reply()?
                .atom,
        ];
        let net_wm_name_atom = conn.intern_atom(false, b"_NET_WM_NAME")?.reply()?.atom;
        let utf8_string_atom = conn.intern_atom(false, b"UTF8_STRING")?.reply()?.atom;
        Ok(Self {
            conn: Arc::new(conn),
            root,
            screen_size,
            workarea_atom,
            current_desktop_atom,
            active_window_atom,
            wm_state_atom,
            wm_pid_atom,
            wine_hwnd_style_atom,
            window_type_atom,
            popup_types,
            net_wm_name_atom,
            utf8_string_atom,
            menu_anchor: MenuAnchor::default(),
        })
    }

    /// Choose where menus open for interactions that carry no coordinates.
    pub fn with_menu_anchor(mut self, anchor: MenuAnchor) -> Self {
        self.menu_anchor = anchor;
        self
    }

    /// Primary action (left click). `x`/`y` are the host-provided root
    /// coordinates of the interaction (where a resulting menu should appear).
    ///
    /// For Wine/Proton apps minimized to the tray or sitting behind another
    /// window, a synthetic click alone may fail to map or raise the main window
    /// under Wayland/XWayland (for example when Wine leaves `WS_VISIBLE` and
    /// `WM_STATE=Normal` set while the X11 window stays `Unmapped`).
    pub fn activate(&self, icon: IconId, x: i32, y: i32) -> Result<()> {
        let before = self.wine_main_window(icon).and_then(|win| {
            let was_mapped = self.is_mapped(win)?;
            let was_active = win == self.active_window();
            Some((win, was_mapped, was_active))
        });

        self.click(icon, BUTTON_LEFT, x, y)?;

        if let Some((win, was_mapped, was_active)) = before {
            if !was_mapped {
                self.ensure_wine_window_shown(win);
            } else if !was_active
                && self.is_mapped(win) == Some(true)
                && self.active_window() != win
            {
                self.request_activate(win);
            }
        }
        Ok(())
    }

    /// Secondary action (middle click).
    pub fn secondary_activate(&self, icon: IconId, x: i32, y: i32) -> Result<()> {
        self.click(icon, BUTTON_MIDDLE, x, y)
    }

    /// Context menu (right click) — most legacy tray icons pop their own menu.
    pub fn context_menu(&self, icon: IconId, x: i32, y: i32) -> Result<()> {
        self.click(icon, BUTTON_RIGHT, x, y)
    }

    /// Scroll by `delta` steps along the given axis (positive = up/right).
    ///
    /// Standard SNI/Qt hosts send `delta` in 1/8th-degree units (`120` = 1 wheel
    /// notch); callers sending small unit counts (`1`, `2`, ...) are preserved.
    pub fn scroll(&self, icon: IconId, delta: i32, horizontal: bool) -> Result<()> {
        if delta == 0 {
            return Ok(());
        }
        let button = match (horizontal, delta > 0) {
            (false, true) => BUTTON_SCROLL_UP,
            (false, false) => BUTTON_SCROLL_DOWN,
            (true, true) => BUTTON_SCROLL_RIGHT,
            (true, false) => BUTTON_SCROLL_LEFT,
        };
        for _ in 0..scroll_steps(delta) {
            self.click(icon, button, 0, 0)?;
        }
        Ok(())
    }

    /// Send a press+release of `button` on the icon window. `root_x`/`root_y`
    /// are the interaction's screen coordinates (from the SNI host) so the app
    /// can place any resulting menu correctly; if zero we fall back to the
    /// configured menu anchor.
    fn click(&self, icon: IconId, button: u8, root_x: i32, root_y: i32) -> Result<()> {
        // Ask the server for the icon's current size so we click its centre.
        let (w, h) = match self.conn.get_geometry(icon)?.reply() {
            Ok(geo) => (geo.width, geo.height),
            Err(_) => (1, 1), // window may have vanished; harmless coordinates
        };
        let (ex, ey) = ((w / 2) as i16, (h / 2) as i16);
        // Hosts that know where the click happened tell us; others (Quickshell
        // sends `Activate(0, 0)`) get the configured screen corner, which is
        // where a bar's tray usually lives.
        let hinted = root_x != 0 || root_y != 0;
        let (rx, ry) = if hinted {
            // A click on a bar lands inside the bar's strip, and a menu that
            // opens there is drawn under the bar (layer surfaces sit above X11
            // popups on Wayland compositors). Keep the point in the work area.
            self.clamp_to_work_area(root_x, root_y)
        } else {
            self.anchor_point(w, h)
        };

        // Apps place any resulting menu at the pointer, not at our event's
        // coordinates. Warp the X pointer to the interaction point so a menu
        // appears by the tray. (On Wayland this is best-effort — Xwayland may
        // ignore it when the real pointer is over a native Wayland surface.)
        if hinted {
            let _ = self
                .conn
                .warp_pointer(x11rb::NONE, self.root, 0, 0, 0, 0, rx, ry);
            let _ = self.conn.flush();
        }

        // Some toolkits ignore the event's root coordinates and ask the server
        // where the icon window is before placing a menu (Java AWT's
        // XTrayIconPeer translates the icon's origin to root coordinates; GTK
        // checks the pointer is over the icon). The icon sits far offscreen
        // inside its container, so those menus would open off screen. Moving
        // the container on screen would make the compositor map it as a window
        // of its own (Hyprland then shows it and counts it on a workspace), so
        // slide the icon *within* the container instead, so that its root
        // coordinates land on the interaction point. The container clips it,
        // nothing shows, and the compositor never hears of it. It stays there
        // until the next interaction moves it again: an app may read the
        // position at any time while it handles the click, and the capture
        // reads the redirected window's own pixmap, which the move leaves alone.
        if !self.slide_icon_to(
            icon,
            i32::from(rx) - i32::from(ex),
            i32::from(ry) - i32::from(ey),
        ) {
            debug!(icon = format_args!("{icon:#010x}"), "icon not slid");
        }

        // Toolkits select button events on the widget that draws the icon, not
        // on the toplevel they docked (Java AWT's tray canvas is a child window
        // of its embedded frame). A `send_event` only propagates *up* the tree,
        // so deliver to the deepest window under the click point instead.
        let (target, ex, ey) = self.deepest_window_at(icon, ex, ey);

        let press = ButtonPressEvent {
            response_type: x11rb::protocol::xproto::BUTTON_PRESS_EVENT,
            detail: button,
            sequence: 0,
            time: x11rb::CURRENT_TIME,
            root: self.root,
            event: target,
            child: x11rb::NONE,
            root_x: rx,
            root_y: ry,
            event_x: ex,
            event_y: ey,
            state: 0u16.into(),
            same_screen: true,
        };
        let mut release = press;
        release.response_type = x11rb::protocol::xproto::BUTTON_RELEASE_EVENT;
        // Reflect the held button in the release event's modifier state.
        let held: u16 = match button {
            BUTTON_LEFT => 0x100,
            BUTTON_MIDDLE => 0x200,
            BUTTON_RIGHT => 0x400,
            _ => 0,
        };
        release.state = held.into();

        self.send_button(icon, press, EventMask::BUTTON_PRESS)?;
        self.send_button(icon, release, EventMask::BUTTON_RELEASE)?;
        self.conn.flush()?;
        debug!(
            icon = format_args!("{icon:#010x}"),
            target = format_args!("{target:#010x}"),
            button,
            "sent click"
        );

        Ok(())
    }

    // SendEvent propagates the payload unchanged. Resolve each event's listener
    // ourselves so decorative children do not leave the parent handling an
    // event addressed to the wrong window, with the wrong local coordinates.
    fn send_button(
        &self,
        icon: IconId,
        mut event: ButtonPressEvent,
        mask: EventMask,
    ) -> Result<()> {
        let source = event.event;
        let (x, y) = (event.event_x, event.event_y);
        loop {
            let attrs = self.conn.get_window_attributes(event.event)?.reply()?;
            if attrs.all_event_masks.contains(mask) {
                let point = self
                    .conn
                    .translate_coordinates(source, event.event, x, y)?
                    .reply()?;
                event.event_x = point.dst_x;
                event.event_y = point.dst_y;
                self.conn.send_event(false, event.event, mask, event)?;
                return Ok(());
            }
            if event.event == icon || attrs.do_not_propagate_mask.contains(mask) {
                return Ok(());
            }
            let parent = self.conn.query_tree(event.event)?.reply()?.parent;
            if parent == x11rb::NONE || parent == self.root {
                return Ok(());
            }
            event.child = event.event;
            event.event = parent;
        }
    }

    /// Move `icon` inside its container so that the icon's origin lands on
    /// the given root coordinates. Returns false when the icon has no
    /// container of ours or the server refused.
    fn slide_icon_to(&self, icon: IconId, root_x: i32, root_y: i32) -> bool {
        let Some(container) = self.container_of(icon) else {
            return false;
        };
        let Ok(cookie) = self.conn.get_geometry(container) else {
            return false;
        };
        let Ok(geometry) = cookie.reply() else {
            return false;
        };
        let aux = ConfigureWindowAux::new()
            .x(root_x - i32::from(geometry.x))
            .y(root_y - i32::from(geometry.y));
        self.conn.configure_window(icon, &aux).is_ok() && self.conn.flush().is_ok()
    }

    /// The deepest viewable descendant of `window` containing (`x`, `y`), with
    /// the point translated into that descendant's coordinates. Falls back to
    /// `window` itself when it has no child there.
    fn deepest_window_at(&self, window: u32, x: i16, y: i16) -> (u32, i16, i16) {
        let (mut target, mut tx, mut ty) = (window, x, y);
        for _ in 0..16 {
            let Ok(cookie) = self.conn.translate_coordinates(window, target, x, y) else {
                break;
            };
            let Ok(reply) = cookie.reply() else {
                break;
            };
            if reply.child == x11rb::NONE {
                break;
            }
            target = reply.child;
            // Point relative to the new target: translate from the icon once more.
            let Ok(cookie) = self.conn.translate_coordinates(window, target, x, y) else {
                break;
            };
            let Ok(inner) = cookie.reply() else {
                break;
            };
            tx = inner.dst_x;
            ty = inner.dst_y;
        }
        (target, tx, ty)
    }

    /// Root coordinates of the icon's centre once parked in the configured
    /// screen corner (used when the host gives no interaction coordinates).
    fn anchor_point(&self, w: u16, h: u16) -> (i16, i16) {
        let (ax, ay, aw, ah) = self.work_area();
        let (w, h) = (i32::from(w), i32::from(h));
        let (x, y) = match self.menu_anchor {
            MenuAnchor::TopRight => (ax + aw - w / 2, ay + h / 2),
            MenuAnchor::TopLeft => (ax + w / 2, ay + h / 2),
            MenuAnchor::BottomRight => (ax + aw - w / 2, ay + ah - h / 2),
            MenuAnchor::BottomLeft => (ax + w / 2, ay + ah - h / 2),
        };
        let limit = i32::from(i16::MAX);
        (x.clamp(0, limit) as i16, y.clamp(0, limit) as i16)
    }

    /// The usable screen in root coordinates for the current desktop, or the
    /// whole screen if the WM does not publish a valid work area.
    fn work_area(&self) -> (i32, i32, i32, i32) {
        let whole = (
            0,
            0,
            i32::from(self.screen_size.0),
            i32::from(self.screen_size.1),
        );
        let desktop = self
            .conn
            .get_property(
                false,
                self.root,
                self.current_desktop_atom,
                AtomEnum::CARDINAL,
                0,
                1,
            )
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .and_then(|reply| reply.value32().and_then(|mut values| values.next()))
            .unwrap_or(0);
        let Some(offset) = desktop.checked_mul(4) else {
            return whole;
        };
        let Ok(cookie) = self.conn.get_property(
            false,
            self.root,
            self.workarea_atom,
            AtomEnum::CARDINAL,
            offset,
            4,
        ) else {
            return whole;
        };
        let Ok(reply) = cookie.reply() else {
            return whole;
        };
        let Some(values) = reply.value32() else {
            return whole;
        };
        let values: Vec<i32> = values
            .take(4)
            .map(|v| v.min(i32::MAX as u32) as i32)
            .collect();
        match values[..] {
            [x, y, w, h] if w > 0 && h > 0 => (x, y, w, h),
            _ => whole,
        }
    }

    /// Pull an interaction point into the work area, so a menu that opens at
    /// the point isn't drawn under a panel.
    fn clamp_to_work_area(&self, x: i32, y: i32) -> (i16, i16) {
        let (ax, ay, aw, ah) = self.work_area();
        let x = x.clamp(ax, (ax + aw - 1).max(ax));
        let y = y.clamp(ay, (ay + ah - 1).max(ay));
        let limit = i32::from(i16::MAX);
        (x.clamp(0, limit) as i16, y.clamp(0, limit) as i16)
    }

    /// The offscreen container the host reparented `icon` into, if any.
    fn container_of(&self, icon: IconId) -> Option<u32> {
        let tree = self.conn.query_tree(icon).ok()?.reply().ok()?;
        (tree.parent != self.root && tree.parent != x11rb::NONE).then_some(tree.parent)
    }

    fn read_cardinal(&self, win: u32, atom: u32) -> Option<u32> {
        self.conn
            .get_property(false, win, atom, AtomEnum::CARDINAL, 0, 1)
            .ok()?
            .reply()
            .ok()?
            .value32()
            .and_then(|mut v| v.next())
    }

    fn is_wine_window(&self, win: u32) -> bool {
        if self.read_cardinal(win, self.wine_hwnd_style_atom).is_some() {
            return true;
        }
        self.conn
            .get_property(false, win, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|reply| {
                reply.value.split(|&b| b == 0).any(|part| {
                    matches!(
                        String::from_utf8_lossy(part).to_ascii_lowercase().as_str(),
                        "steam_proton" | "wine" | "wine64"
                    )
                })
            })
            .unwrap_or(false)
    }

    fn has_popup_type(&self, win: u32) -> bool {
        self.conn
            .get_property(false, win, self.window_type_atom, AtomEnum::ATOM, 0, 16)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|vals| vals.collect::<Vec<_>>()))
            .map(|atoms| atoms.iter().any(|a| self.popup_types.contains(a)))
            .unwrap_or(false)
    }

    fn has_title(&self, win: u32) -> Option<String> {
        for (atom, ty) in [
            (self.net_wm_name_atom, self.utf8_string_atom),
            (u32::from(AtomEnum::WM_NAME), u32::from(AtomEnum::STRING)),
        ] {
            if let Ok(Ok(reply)) = self
                .conn
                .get_property(false, win, atom, ty, 0, 512)
                .map(|c| c.reply())
            {
                if !reply.value.is_empty() {
                    return Some(String::from_utf8_lossy(&reply.value).into_owned());
                }
            }
        }
        None
    }

    fn active_window(&self) -> u32 {
        self.conn
            .get_property(
                false,
                self.root,
                self.active_window_atom,
                AtomEnum::WINDOW,
                0,
                1,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut v| v.next()))
            .unwrap_or(x11rb::NONE)
    }

    fn is_mapped(&self, win: u32) -> Option<bool> {
        let attrs = self.conn.get_window_attributes(win).ok()?.reply().ok()?;
        Some(attrs.map_state != MapState::UNMAPPED)
    }

    fn has_wm_state(&self, win: u32) -> bool {
        self.conn
            .get_property(
                false,
                win,
                self.wm_state_atom,
                self.wm_state_atom,
                0,
                2,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| !r.value.is_empty())
            .unwrap_or(false)
    }

    fn is_ws_visible(&self, win: u32) -> bool {
        self.read_cardinal(win, self.wine_hwnd_style_atom)
            .map(|s| s & WS_VISIBLE != 0)
            .unwrap_or(false)
    }

    /// Return the app's main Wine window (if any).
    ///
    /// Bottles/Wine tray icons are commonly owned by `explorer.exe`, whose X11
    /// client id and PID differ from the app's main window. When the icon
    /// belongs to `explorer.exe`, also match non-explorer Wine windows sharing
    /// the same `WINEPREFIX`.
    fn wine_main_window(&self, icon: IconId) -> Option<u32> {
        let icon_pid = self.read_cardinal(icon, self.wm_pid_atom);
        let icon_is_explorer = icon_pid.is_some_and(is_wine_explorer_pid);
        let icon_prefix = if icon_is_explorer {
            icon_pid.and_then(read_proc_wineprefix)
        } else {
            None
        };

        let mask = self.conn.setup().resource_id_mask;
        let client_bits = icon & !mask;
        let icon_is_wine = self.is_wine_window(icon);

        let tree = self.conn.query_tree(self.root).ok()?.reply().ok()?;
        let mut best: Option<((bool, bool, u64), u32)> = None;
        let mut saw_wine = icon_is_wine;

        for &win in &tree.children {
            if win == icon {
                continue;
            }
            let same_client = (win & !mask) == client_bits;
            let win_pid = self.read_cardinal(win, self.wm_pid_atom);
            let same_pid = icon_pid.is_some() && win_pid == icon_pid;
            let same_prefix = icon_prefix.is_some()
                && win_pid.is_some_and(|pid| {
                    !is_wine_explorer_pid(pid)
                        && read_proc_wineprefix(pid).as_deref() == icon_prefix.as_deref()
                });
            if !same_client && !same_pid && !same_prefix {
                continue;
            }
            let win_is_wine = self.is_wine_window(win);
            if !saw_wine && !win_is_wine {
                continue;
            }
            saw_wine |= win_is_wine;
            if self.has_popup_type(win) {
                continue;
            }
            let Some(title) = self.has_title(win) else {
                continue;
            };
            if WINE_HELPERS.contains(&title.as_str()) {
                continue;
            }
            let style = self.read_cardinal(win, self.wine_hwnd_style_atom);
            if let Some(s) = style {
                if s & WS_CHILD != 0 {
                    continue;
                }
            }
            let Ok(Ok(geo)) = self.conn.get_geometry(win).map(|c| c.reply()) else {
                continue;
            };
            if geo.width < 120 || geo.height < 80 {
                continue;
            }
            let wm_state = self.has_wm_state(win);
            let visible = style.map(|s| s & WS_VISIBLE != 0).unwrap_or(false);
            let area = u64::from(geo.width) * u64::from(geo.height);
            let score = (wm_state, visible, area);
            if best.is_none_or(|(best_score, _)| score > best_score) {
                best = Some((score, win));
            }
        }

        if !saw_wine {
            return None;
        }
        best.map(|(_, win)| win)
    }

    /// Wait briefly for Wine to map `win` on its own; if it remains unmapped
    /// while `WS_VISIBLE` is set, map/raise it and request activation.
    fn ensure_wine_window_shown(&self, win: u32) {
        let deadline = Instant::now() + ACTIVATE_MAP_TIMEOUT;
        while Instant::now() < deadline {
            if self.is_mapped(win) == Some(true) {
                if self.active_window() != win {
                    self.request_activate(win);
                }
                return;
            }
            thread::sleep(ACTIVATE_POLL_INTERVAL);
        }

        if self.is_mapped(win) == Some(false) && self.is_ws_visible(win) {
            let _ = self.conn.map_window(win);
            let _ = self
                .conn
                .configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
            let _ = self.conn.flush();
            debug!(
                window = format_args!("{win:#010x}"),
                "mapped stuck Wine window after tray activate"
            );
            self.request_activate(win);
        }
    }

    /// Ask the window manager to raise and focus `win` (source = pager/taskbar).
    fn request_activate(&self, win: u32) {
        let msg = ClientMessageEvent::new(
            32,
            win,
            self.active_window_atom,
            [2, x11rb::CURRENT_TIME, 0, 0, 0],
        );
        let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
        let _ = self.conn.send_event(false, self.root, mask, msg);
        let _ = self.conn.flush();
        debug!(window = format_args!("{win:#010x}"), "requested _NET_ACTIVE_WINDOW");
    }
}

fn parse_wineprefix_from_environ(bytes: &[u8]) -> Option<String> {
    bytes.split(|&b| b == 0).find_map(|entry| {
        let value = entry.strip_prefix(b"WINEPREFIX=")?;
        let s = std::str::from_utf8(value).ok()?.trim_end_matches('/');
        (!s.is_empty()).then(|| s.to_owned())
    })
}

fn read_proc_wineprefix(pid: u32) -> Option<String> {
    let bytes = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    parse_wineprefix_from_environ(&bytes)
}

fn is_explorer_cmdline(bytes: &[u8]) -> bool {
    let Some(first) = bytes.split(|&b| b == 0).find(|part| !part.is_empty()) else {
        return false;
    };
    let s = String::from_utf8_lossy(first);
    let base = s
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(s.as_ref())
        .trim();
    Path::new(base)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("explorer.exe"))
}

fn is_wine_explorer_pid(pid: u32) -> bool {
    std::fs::read(format!("/proc/{pid}/cmdline"))
        .ok()
        .is_some_and(|bytes| is_explorer_cmdline(&bytes))
}

/// Convert an SNI scroll `delta` to discrete X11 wheel clicks.
fn scroll_steps(delta: i32) -> u32 {
    let abs = delta.unsigned_abs();
    if abs >= SCROLL_WHEEL_STEP {
        (abs / SCROLL_WHEEL_STEP).min(10)
    } else {
        abs.min(10)
    }
}

#[cfg(test)]
mod tests;
