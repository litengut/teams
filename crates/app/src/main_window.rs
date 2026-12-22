//! Owns the main window so it can be closed into the tray and opened again.
//!
//! GPUI cannot hide a window on Wayland, so on Linux (and macOS, which reuses this
//! path) "close to tray" really closes the main window while the app (tray,
//! notifications, calls) keeps running; the tray or a second start opens a fresh one.
//! Windows hides the window natively instead.

use std::rc::Rc;

use gpui_kit::*;

type Opener = Rc<dyn Fn(&mut App) -> Option<AnyWindowHandle>>;

pub struct MainWindow {
    handle: Option<AnyWindowHandle>,
    open: Opener,
    hiding: bool,
    /// Closed for good while other windows were open: the app quits with the last of them.
    left_others: bool,
}

impl Global for MainWindow {}

/// Opens the first main window with `open` and remembers how to open the next one.
pub fn install(
    open: impl Fn(&mut App) -> Option<AnyWindowHandle> + 'static,
    cx: &mut App,
) -> Option<AnyWindowHandle> {
    let open: Opener = Rc::new(open);
    cx.set_global(MainWindow {
        handle: None,
        open: open.clone(),
        hiding: false,
        left_others: false,
    });
    let handle = open(cx);
    cx.global_mut::<MainWindow>().handle = handle;
    handle
}

fn main_mut(cx: &mut App) -> Option<&mut MainWindow> {
    cx.has_global::<MainWindow>()
        .then(|| cx.global_mut::<MainWindow>())
}

pub fn current(cx: &App) -> Option<AnyWindowHandle> {
    cx.try_global::<MainWindow>().and_then(|main| main.handle)
}

/// The next close of the main window goes to the tray instead of quitting.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn mark_hiding(cx: &mut App) {
    if let Some(main) = main_mut(cx) {
        main.hiding = true;
    }
}

/// Whether the next close of the main window goes to the tray (set by `mark_hiding` on Linux and macOS).
pub fn closes_into_tray(cx: &App) -> bool {
    cx.try_global::<MainWindow>()
        .is_some_and(|main| main.hiding)
}

/// Closes the main window into the tray. Deferred: the window's views may be on the stack.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn hide(cx: &mut App) {
    let Some(handle) = current(cx) else {
        return;
    };
    mark_hiding(cx);
    cx.defer(move |cx| {
        if handle
            .update(cx, |_, window, _| window.remove_window())
            .is_err()
        {
            note_closed(handle.window_id(), false, false, cx);
        }
    });
}

/// Brings the main window to the front, opening a new one if it was closed into the tray.
/// Deferred: building the shell updates entities that may be on the stack.
pub fn show(cx: &mut App) {
    show_for_launch(None, cx);
}

/// [`show`] for a launch the desktop gave `activation_token`: the window uses it, which ends
/// the launch (on GNOME, its busy cursor).
pub fn show_for_launch(activation_token: Option<String>, cx: &mut App) {
    cx.defer(move |cx| {
        if let Some(handle) = current(cx)
            && handle
                .update(cx, |_, window, _| {
                    hand_activation_token(activation_token.clone());
                    window.activate_window();
                })
                .is_ok()
        {
            // A hidden app stays hidden when only its window is raised, e.g. after the account
            // menu of another account asked for this one.
            #[cfg(target_os = "macos")]
            cx.activate(true);
            return;
        }
        let Some(open) = cx.try_global::<MainWindow>().map(|main| main.open.clone()) else {
            return;
        };
        let launched = activation_token.is_some();
        hand_activation_token(activation_token);
        let handle = open(cx);
        if launched && handle.is_none() {
            // No window took the token: drop it, so an unrelated window opened later
            // (a ringing call, a toast) is not activated with it.
            drop_activation_token();
        }
        if let Some(main) = main_mut(cx) {
            main.handle = handle;
            main.hiding = false;
            main.left_others = false;
        }
        if let Some(handle) = handle {
            handle
                .update(cx, |_, window, _| window.activate_window())
                .ok();
        }
        cx.activate(true);
    });
}

/// Call from `on_window_closed`. Returns true when the app should quit: the main window closed
/// and not into the tray, and no window on an account beside it is left. `extra` is whether the
/// closed window was one of those, `more` whether others are open.
pub fn note_closed(window_id: WindowId, extra: bool, more: bool, cx: &mut App) -> bool {
    let Some(main) = main_mut(cx) else {
        return false;
    };
    if extra {
        return main.left_others && !more;
    }
    if main.handle.map(|handle| handle.window_id()) != Some(window_id) {
        return false;
    }
    main.handle = None;
    let quits = !std::mem::take(&mut main.hiding);
    main.left_others = quits && more;
    quits && !more
}

/// Whether the app quits with the last window beside the main one.
pub fn quits_with_last_window(cx: &App) -> bool {
    cx.try_global::<MainWindow>()
        .is_some_and(|main| main.left_others)
}

/// Whether the main window is currently closed: into the tray, or with other windows left open.
pub fn is_hidden(cx: &App) -> bool {
    cx.try_global::<MainWindow>()
        .is_some_and(|main| main.handle.is_none())
}

/// Lets the main window, opened or activated next, use the activation token of the launch that
/// asked for it. Wayland only: the app has no such token elsewhere.
pub fn hand_activation_token(activation_token: Option<String>) {
    #[cfg(target_os = "linux")]
    if activation_token.is_some() {
        gpui_linux::hand_activation_token(activation_token);
    }
    #[cfg(not(target_os = "linux"))]
    drop(activation_token);
}

fn drop_activation_token() {
    #[cfg(target_os = "linux")]
    gpui_linux::hand_activation_token(None);
}
