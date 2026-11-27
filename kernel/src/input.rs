//! SparkOS Desktop V1.4 — Input Event Architecture
//!
//! Provides a standardized 32-Byte Wire-Format `InputEvent` model, per-process event queues,
//! MouseMove event coalescing, focus-gated keyboard routing, window focus/resize events,
//! and bounded memory allocation.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

pub const MOD_CTRL: u8 = 1;
pub const MOD_SHIFT: u8 = 2;
pub const MOD_ALT: u8 = 8;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventType {
    None = 0,
    MouseMove = 1,
    MouseButtonDown = 2,
    MouseButtonUp = 3,
    KeyDown = 4,
    KeyUp = 5,
    WindowFocus = 6,
    WindowResize = 7,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiAction {
    None,
    RedrawWindow(u64),
    RequestClose(u64, u64),
    DestroyWindow(u64, u64),
    ToggleTheme,
    TerminatePid(u64),
}

pub fn execute_ui_action(action: UiAction) {
    match action {
        UiAction::None => {}
        UiAction::RedrawWindow(wid) => {
            let mut wm = crate::wm::WM.lock();
            let geom = wm.windows.iter().find(|w| w.window_id == wid).map(|w| (w.x, w.y, w.width, w.height));
            if let Some((x, y, w, h)) = geom {
                wm.mark_window_damage(x, y, w, h);
            }
        }
        UiAction::RequestClose(caller_pid, wid) => {
            let _ = crate::wm::WM.lock().request_close_window(caller_pid, wid);
        }
        UiAction::DestroyWindow(caller_pid, wid) => {
            let _ = crate::wm::WM.lock().destroy_window(caller_pid, wid);
        }
        UiAction::ToggleTheme => {
            // Snapshot under WM, render after releasing it and all input instance locks.
            let windows: Vec<_> = crate::wm::WM.lock().windows.iter()
                .map(|w| (w.window_id, w.surface_id, w.owner_pid, w.width, w.height)).collect();
            for (wid, sid, pid, width, height) in windows {
                crate::app_registry::rerender_app_surface(wid, sid, pid, width, height);
            }
            let mut wm = crate::wm::WM.lock();
            wm.mark_full_damage();
            wm.mark_top_bar_damage();
        }
        UiAction::TerminatePid(pid) => {
            // Kernel process / init protection
            if pid <= 1 {
                return;
            }
            crate::task::process::SCHEDULER.lock().exit_process(pid, 1);
            crate::wm::WM.lock().cleanup_windows_for_pid(pid);
            crate::surface::cleanup_surfaces_for_pid(pid);
            crate::input::cleanup_input_for_pid(pid);
            crate::permission::PERMISSION_MANAGER.lock().unregister_process(pid);
            let mut wm = crate::wm::WM.lock();
            wm.mark_full_damage();
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputEvent {
    pub event_type: u8,       // 1 byte (EventType)
    pub modifiers: u8,        // 1 byte (Bit 0: Ctrl, Bit 1: Shift, Bit 3: Alt)
    pub key_code: u8,         // 1 byte
    pub mouse_button: u8,     // 1 byte (1: Left, 2: Right, 3: Middle)
    pub wheel_delta: i8,      // 1 byte (+1: Up, -1: Down)
    pub _reserved: [u8; 3],   // 3 bytes padding
    pub mouse_x: i32,         // 4 bytes (Pencere-içi yerel X / Genişlik)
    pub mouse_y: i32,         // 4 bytes (Pencere-içi yerel Y / Yükseklik)
    pub timestamp: u64,       // 8 bytes (Sistem zaman damgası)
    pub _padding: [u8; 8],    // 8 bytes padding -> Toplam 32 byte
}

// 32-byte wire-format ABI doğrulaması
const _: () = {
    assert!(core::mem::size_of::<InputEvent>() == 32);
    assert!(core::mem::offset_of!(InputEvent, event_type) == 0);
    assert!(core::mem::offset_of!(InputEvent, modifiers) == 1);
    assert!(core::mem::offset_of!(InputEvent, key_code) == 2);
    assert!(core::mem::offset_of!(InputEvent, mouse_button) == 3);
    assert!(core::mem::offset_of!(InputEvent, wheel_delta) == 4);
    assert!(core::mem::offset_of!(InputEvent, mouse_x) == 8);
    assert!(core::mem::offset_of!(InputEvent, mouse_y) == 12);
    assert!(core::mem::offset_of!(InputEvent, timestamp) == 16);
};

pub const MAX_QUEUE_CAPACITY: usize = 64;

#[derive(Debug, Clone)]
pub struct EventQueue {
    pub buffer: Vec<InputEvent>,
}

impl EventQueue {
    pub const fn new() -> Self {
        Self { buffer: Vec::new() }
    }

    /// Olayı kuyruğa ekler; MouseMove olaylarını coalescing (birleştirme) yaparak
    /// kuyruğun dolmasını engeller, klavye ve pencere olaylarını FIFO korur.
    pub fn push(&mut self, ev: InputEvent) {
        // 1. MouseMove Coalescing: Eğer gelen olay MouseMove ise ve kuyruğun sonunda
        // zaten bir MouseMove varsa, yeni bir slot tüketmek yerine koordinatları güncelle
        if ev.event_type == EventType::MouseMove as u8 {
            if let Some(last_ev) = self.buffer.last_mut() {
                if last_ev.event_type == EventType::MouseMove as u8 {
                    last_ev.mouse_x = ev.mouse_x;
                    last_ev.mouse_y = ev.mouse_y;
                    last_ev.timestamp = ev.timestamp;
                    last_ev.modifiers = ev.modifiers;
                    return;
                }
            }
        }

        // 2. Kapasite Sınırı Denetimi
        crate::perf::queue_sample(self.buffer.len().saturating_add(1).min(MAX_QUEUE_CAPACITY), self.buffer.len() >= MAX_QUEUE_CAPACITY);
        if self.buffer.len() >= MAX_QUEUE_CAPACITY {
            // Önce kuyruktaki en eski MouseMove olayını düşür
            if let Some(pos) = self.buffer.iter().position(|e| e.event_type == EventType::MouseMove as u8) {
                self.buffer.remove(pos);
            } else {
                // Kuyruk sadece kritik olaylarla doluysa en eski olayı düşür (bounded memory)
                self.buffer.remove(0);
            }
        }

        self.buffer.push(ev);
    }

    pub fn pop(&mut self) -> Option<InputEvent> {
        if self.buffer.is_empty() {
            None
        } else {
            Some(self.buffer.remove(0))
        }
    }

    pub fn len(&self) -> usize {
        self.buffer.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }
}

pub static INPUT_QUEUES: crate::sync::IrqMutex<BTreeMap<u64, EventQueue>> = crate::sync::IrqMutex::new(BTreeMap::new());

// Built-in apps consume input synchronously. Their stub Ring-3 processes do not
// poll SYS_POLL_EVENT, so duplicating events into queues only fills them forever.
// Lock order: KERNEL_INPUT_OWNERS -> INPUT_QUEUES; neither calls WM or scheduler.
pub(crate) static KERNEL_INPUT_OWNERS: crate::sync::IrqMutex<BTreeSet<u64>> = crate::sync::IrqMutex::new(BTreeSet::new());

pub fn register_kernel_input_owner(pid: u64) {
    let mut owners = KERNEL_INPUT_OWNERS.lock();
    owners.insert(pid);
    INPUT_QUEUES.lock().remove(&pid);
}

/// Bir sürece olay gönderir
pub fn deliver_event_to_pid(pid: u64, ev: InputEvent) {
    let owners = KERNEL_INPUT_OWNERS.lock();
    if owners.contains(&pid) { return; }
    let mut queues = INPUT_QUEUES.lock();
    queues.entry(pid).or_insert_with(EventQueue::new).push(ev);
}

/// Süreç sonlandığında olay kuyruğunu sızıntısız temizler
pub fn cleanup_input_for_pid(pid: u64) {
    let mut owners = KERNEL_INPUT_OWNERS.lock();
    owners.remove(&pid);
    let mut queues = INPUT_QUEUES.lock();
    if queues.remove(&pid).is_some() {
        crate::serial_println!("[INPUT] Cleaned up event queue for terminating PID {}", pid);
    }
}

/// Routes mouse button down: handles window interactions (focus, drag, resize, buttons),
/// desktop icons, launcher, crash modals, and delivers InputEvent to client surface.
pub fn route_mouse_down(cx: i32, cy: i32) {
    let _timing = crate::perf::Span::new(crate::perf::Metric::InputDispatch);
    crate::perf::mouse_dispatched();
    let mut wm = crate::wm::WM.lock();
    wm.mark_damage(cx.saturating_sub(4), cy.saturating_sub(4), 28, 28);
    let event_target = wm.handle_mouse_down(cx, cy);
    let app_to_spawn = wm.pending_spawn_app.take();
    drop(wm);

    if let Some((wid, owner_pid)) = event_target {
        let (local_x, local_y, target_surf_id, win_w, win_h) = {
            let wm = crate::wm::WM.lock();
            if let Some(w) = wm.windows.iter().find(|w| w.window_id == wid) {
                let surf_reg = crate::surface::SURFACE_REGISTRY.read();
                let (surf_w, surf_h) = if let Some(surf) = surf_reg.iter().find(|s| s.surface_id == w.surface_id) {
                    (surf.width as i32, surf.height as i32)
                } else {
                    (w.width as i32, w.height as i32)
                };
                let (lx, ly) = if w.state == crate::wm::WindowState::Fullscreen {
                    let screen_w = unsafe { crate::gui::VESA.width as i32 };
                    let screen_h = unsafe { crate::gui::VESA.height as i32 };
                    let off_x = (screen_w.saturating_sub(surf_w)) / 2;
                    let off_y = (screen_h.saturating_sub(surf_h)) / 2;
                    (cx - off_x, cy - off_y)
                } else {
                    (cx - w.x, cy - (w.y + 20))
                };
                (lx, ly, Some(w.surface_id), w.width, w.height)
            } else {
                (cx, cy, None, crate::files_app::FILES_WIDTH, crate::files_app::FILES_HEIGHT)
            }
        };

        let ev = InputEvent {
            event_type: EventType::MouseButtonDown as u8,
            modifiers: 0,
            key_code: 0,
            mouse_button: 1,
            wheel_delta: 0,
            _reserved: [0; 3],
            mouse_x: local_x,
            mouse_y: local_y,
            timestamp: crate::interrupts::get_tick(),
            _padding: [0; 8],
        };
        deliver_event_to_pid(owner_pid, ev);

        if local_x >= 0 && local_y >= 0 && (local_x as u32) < win_w && (local_y as u32) < win_h {
            let clamped_lx = local_x as u32;
            let clamped_ly = local_y as u32;
            let mut ui_action = UiAction::None;

            // 1. Files.app
            let is_files = {
                let mut files = crate::files_app::FILES_INSTANCES.lock();
                if let Some(files_state) = files.get_mut(&wid) {
                    files_state.handle_mouse_click(clamped_lx, clamped_ly);
                    if let Some(target_sid) = target_surf_id {
                        if let Some((surf_ptr, rw, rh)) = crate::surface::get_surface_render_target(target_sid, owner_pid, win_w, win_h) {
                            files_state.render_to_surface(surf_ptr, rw, rh);
                        }
                    }
                    true
                } else {
                    false
                }
            };

            // 2. Editor.app
            let is_editor = if !is_files {
                let mut editors = crate::editor_app::EDITOR_INSTANCES.lock();
                if let Some(editor_state) = editors.get_mut(&wid) {
                    editor_state.handle_mouse_click(clamped_lx, clamped_ly, win_w, win_h);
                    if let Some(target_sid) = target_surf_id {
                        if let Some((surf_ptr, rw, rh)) = crate::surface::get_surface_render_target(target_sid, owner_pid, win_w, win_h) {
                            editor_state.render_to_surface(surf_ptr, rw, rh);
                        }
                    }
                    if editor_state.pending_close {
                        ui_action = UiAction::DestroyWindow(owner_pid, wid);
                    } else {
                        ui_action = UiAction::RedrawWindow(wid);
                    }
                    true
                } else {
                    false
                }
            } else {
                false
            };

            // 3. Browser.app
            let is_browser = if !is_files && !is_editor {
                let mut browsers = crate::browser_app::BROWSER_INSTANCES.lock();
                if let Some(browser_state) = browsers.get_mut(&wid) {
                    browser_state.handle_mouse_click(clamped_lx, clamped_ly);
                    if let Some(target_sid) = target_surf_id {
                        if let Some((surf_ptr, rw, rh)) = crate::surface::get_surface_render_target(target_sid, owner_pid, win_w, win_h) {
                            browser_state.render_to_surface(surf_ptr, rw, rh);
                        }
                    }
                    ui_action = UiAction::RedrawWindow(wid);
                    true
                } else {
                    false
                }
            } else {
                false
            };

            // 4. TaskMgr.app
            let is_taskmgr = if !is_files && !is_editor && !is_browser {
                let mut taskmgrs = crate::taskmgr_app::TASKMGR_INSTANCES.lock();
                if let Some(tm_state) = taskmgrs.get_mut(&wid) {
                    let res = tm_state.handle_mouse_click(clamped_lx, clamped_ly, win_w, win_h);
                    match res {
                        crate::taskmgr_app::TaskMgrAction::Redraw => {
                            if let Some(target_sid) = target_surf_id {
                                if let Some((surf_ptr, rw, rh)) = crate::surface::get_surface_render_target(target_sid, owner_pid, win_w, win_h) {
                                    tm_state.render_to_surface(surf_ptr, rw, rh);
                                }
                            }
                            ui_action = UiAction::RedrawWindow(wid);
                        }
                        crate::taskmgr_app::TaskMgrAction::TerminatePid(kpid) => {
                            ui_action = UiAction::TerminatePid(kpid);
                        }
                        crate::taskmgr_app::TaskMgrAction::None => {}
                    }
                    true
                } else {
                    false
                }
            } else {
                false
            };

            // 5. Settings.app
            if !is_files && !is_editor && !is_browser && !is_taskmgr {
                let mut settings = crate::settings_app::SETTINGS_INSTANCES.lock();
                if let Some(settings_state) = settings.get_mut(&wid) {
                    let changed = settings_state.handle_mouse_click(clamped_lx, clamped_ly);
                    if changed != crate::settings_app::SettingsAction::None {
                        if let Some(target_sid) = target_surf_id {
                            if let Some((surf_ptr, rw, rh)) = crate::surface::get_surface_render_target(target_sid, owner_pid, win_w, win_h) {
                                settings_state.render_to_surface(surf_ptr, rw, rh);
                            }
                        }
                        ui_action = if changed == crate::settings_app::SettingsAction::ThemeChanged {
                            UiAction::ToggleTheme
                        } else { UiAction::RedrawWindow(wid) };
                    }
                }
            }

            execute_ui_action(ui_action);
        }
    } else if let Some(app_id) = app_to_spawn {
        let _ = crate::app_registry::spawn_registered_app(app_id);
    } else if crate::crash_reporter::CRASH_REPORTER.lock().active_crash.is_some() {
        let screen_w = unsafe { crate::gui::VESA.width as i32 };
        let screen_h = unsafe { crate::gui::VESA.height as i32 };
        let mw = 260;
        let mh = 160;
        let mx = (screen_w - mw) / 2;
        let my = (screen_h - mh) / 2;
        if cx >= mx + 70 && cx <= mx + 190 && cy >= my + 118 && cy <= my + 142 {
            crate::crash_reporter::CRASH_REPORTER.lock().dismiss_active_crash();
        }
    } else if let Some(action) = crate::desktop::DESKTOP_ENV.lock().handle_mouse_click(cx as u16, cy as u16, crate::interrupts::get_tick()) {
        let (res, app_name) = match action {
            crate::desktop::DesktopIconAction::OpenHome => {
                (crate::files_app::spawn_files_app("files.app"), "files.app")
            }
            crate::desktop::DesktopIconAction::OpenTerminal => {
                (crate::terminal_app::spawn_terminal_app("terminal.app"), "terminal.app")
            }
            crate::desktop::DesktopIconAction::OpenEditor => {
                (crate::editor_app::spawn_editor_app("editor.app", None), "editor.app")
            }
            crate::desktop::DesktopIconAction::OpenTaskMgr => {
                (crate::taskmgr_app::spawn_taskmgr_app("taskmgr.app"), "taskmgr.app")
            }
            crate::desktop::DesktopIconAction::OpenSettings => {
                (crate::settings_app::spawn_settings_app("settings.app"), "settings.app")
            }
            crate::desktop::DesktopIconAction::OpenApplications => {
                crate::wm::WM.lock().launcher_open = true;
                (Ok(0), "launcher")
            }
            crate::desktop::DesktopIconAction::OpenBrowser => {
                (crate::browser_app::spawn_browser_app("browser.app"), "browser.app")
            }
        };
        if let Err(_e) = res {
            crate::crash_reporter::CRASH_REPORTER.lock().report_process_crash(
                0,
                app_name,
                "Failed to allocate memory/process resources",
            );
        }
    } else if cy < 24 && cx > 1000 {
        crate::network_manager::NETWORK_MANAGER.lock().toggle_popup();
    }
}

/// Routes mouse button up: stops dragging and resizing, performs edge snapping, and delivers MouseButtonUp event.
pub fn route_mouse_up(cx: i32, cy: i32) {
    let _timing = crate::perf::Span::new(crate::perf::Metric::InputDispatch);
    crate::perf::mouse_dispatched();
    let mut wm = crate::wm::WM.lock();
    wm.mark_damage(cx.saturating_sub(4), cy.saturating_sub(4), 28, 28);
    if let Some((_wid, owner_pid)) = wm.handle_mouse_up() {
        let ev = InputEvent {
            event_type: EventType::MouseButtonUp as u8,
            modifiers: 0,
            key_code: 0,
            mouse_button: 1,
            wheel_delta: 0,
            _reserved: [0; 3],
            mouse_x: 0,
            mouse_y: 0,
            timestamp: crate::interrupts::get_tick(),
            _padding: [0; 8],
        };
        deliver_event_to_pid(owner_pid, ev);
    }
}

/// Routes mouse movement: updates dragging, resizing, hover cursor state, and delivers MouseMove to hovered window client.
pub fn route_mouse_move(cx: i32, cy: i32, last_x: i32, last_y: i32) {
    let _timing = crate::perf::Span::new(crate::perf::Metric::InputDispatch);
    crate::perf::mouse_dispatched();
    let mut wm = crate::wm::WM.lock();
    wm.mark_damage(last_x.saturating_sub(4), last_y.saturating_sub(4), 28, 28);
    wm.mark_damage(cx.saturating_sub(4), cy.saturating_sub(4), 28, 28);
    wm.handle_mouse_move(cx, cy);
    if wm.resizing_window.is_some() || wm.dragging_window.is_some() {
        return;
    }
    if let Some(target_id) = wm.hit_test(cx, cy) {
        if let Some(win) = wm.windows.iter().find(|w| w.window_id == target_id) {
            let local_x = cx - win.x;
            let local_y = cy - (win.y + 20);
            if local_y >= 0 {
                let ev = InputEvent {
                    event_type: EventType::MouseMove as u8,
                    modifiers: 0,
                    key_code: 0,
                    mouse_button: 0,
                    wheel_delta: 0,
                    _reserved: [0; 3],
                    mouse_x: local_x,
                    mouse_y: local_y,
                    timestamp: crate::interrupts::get_tick(),
                    _padding: [0; 8],
                };
                deliver_event_to_pid(win.owner_pid, ev);
            }
        }
    }
}

/// Legacy dispatch helper for direct coordinate injection.
pub fn dispatch_mouse_event(global_x: i32, global_y: i32, button: u8, pressed: bool) -> Option<u64> {
    if pressed && button > 0 {
        route_mouse_down(global_x, global_y);
    } else if !pressed && button > 0 {
        route_mouse_up(global_x, global_y);
    } else {
        route_mouse_move(global_x, global_y, global_x, global_y);
    }
    let wm = crate::wm::WM.lock();
    wm.hit_test(global_x, global_y).and_then(|wid| wm.windows.iter().find(|w| w.window_id == wid).map(|w| w.owner_pid))
}

/// Klavye olayını işler: Kesinlikle YALNIZCA o an odaklı pencerenin sahibine iletir (Focus-Gated Routing).
pub fn dispatch_keyboard_event(key_code: u8, pressed: bool, modifiers: u8) -> Option<u64> {
    let _timing = crate::perf::Span::new(crate::perf::Metric::InputDispatch);
    #[cfg(feature = "perf-metrics")]
    if pressed && key_code == 0x43 { crate::perf::start_recording(); return None; }
    #[cfg(feature = "perf-metrics")]
    if pressed && key_code == 0x44 { crate::perf::stop_report(); return None; }

    let is_ctrl = (modifiers & MOD_CTRL != 0) || crate::keyboard::is_ctrl_pressed();
    let is_alt = (modifiers & MOD_ALT != 0) || crate::keyboard::is_alt_pressed();
    let is_shift = (modifiers & MOD_SHIFT != 0) || crate::keyboard::is_shift_pressed();

    // 1. Alt Release commit for Alt+Tab Switcher
    if !is_alt || (!pressed && key_code == 0x38) {
        let mut wm = crate::wm::WM.lock();
        if wm.alt_tab.active {
            let res = wm.alt_tab_commit();
            let owner = res.and_then(|fid| wm.windows.iter().find(|w| w.window_id == fid).map(|w| w.owner_pid));
            return owner;
        }
    }

    // 2. Escape: cancel Alt+Tab Switcher or close Launcher if active
    if pressed && key_code == 0x01 {
        let mut wm = crate::wm::WM.lock();
        if wm.alt_tab.active {
            wm.alt_tab_cancel();
            return None;
        }
        if wm.launcher_open {
            wm.launcher_open = false;
            wm.mark_launcher_damage();
            return None;
        }
    }

    // 2b. Launcher Keyboard Navigation (Up/Down/Enter)
    if pressed {
        let mut wm = crate::wm::WM.lock();
        if wm.launcher_open {
            if key_code == 0x48 { // Up Arrow
                wm.launcher_nav_up();
                return None;
            } else if key_code == 0x50 { // Down Arrow
                wm.launcher_nav_down();
                return None;
            } else if key_code == 0x1C { // Enter
                let selected_app = wm.launcher_get_selected_app();
                wm.launcher_open = false;
                wm.mark_launcher_damage();
                drop(wm);

                if let Some(app_id) = selected_app {
                    let _ = crate::app_registry::spawn_registered_app(app_id);
                }
                return None;
            }
        }
    }

    // 3. Alt-Tab / Alt-Shift-Tab Window Switcher Shortcut
    if pressed && key_code == 0x0F && is_alt {
        let mut wm = crate::wm::WM.lock();
        wm.alt_tab_press(is_shift);
        return None;
    }

    // 4. Global Shortcut: Ctrl+Alt+T or F1 -> Open/Spawn Terminal
    if pressed && ((key_code == 0x14 && is_ctrl && is_alt) || key_code == 0x3B) {
        let res = crate::terminal_app::spawn_terminal_app("terminal.app");
        match res {
            Ok(pid) => {
                crate::serial_println!("[INPUT] Successfully spawned Terminal PID {}", pid);
            }
            Err(e) => {
                crate::serial_println!("[INPUT] Failed to spawn Terminal: {:?}", e);
                crate::crash_reporter::CRASH_REPORTER.lock().report_process_crash(
                    0,
                    "terminal.app",
                    "Spawning Failed (Memory/Process Limit)",
                );
            }
        }
        return res.ok();
    }

    // 5. Global Shortcut: Ctrl+Escape -> Toggle Application Launcher Menu
    if pressed && key_code == 0x01 && is_ctrl {
        let mut wm = crate::wm::WM.lock();
        wm.launcher_open = !wm.launcher_open;
        wm.mark_launcher_damage();
        return None;
    }

    let (focused_pid, focused_win_id, focused_surf_id, focused_win_w, focused_win_h) = {
        let wm = crate::wm::WM.lock();
        let fid = wm.focused_window?;
        let win = wm.windows.iter().find(|w| w.window_id == fid)?;
        (win.owner_pid, fid, win.surface_id, win.width, win.height)
    };

    // 2. Check Alt-F4 Window Close Shortcut
    if pressed && key_code == 0x3E && (modifiers & MOD_ALT != 0 || crate::keyboard::is_alt_pressed()) {
        let _ = crate::wm::WM.lock().request_close_window(focused_pid, focused_win_id);
        return Some(focused_pid);
    }

    let ev_type = if pressed { EventType::KeyDown } else { EventType::KeyUp };
    let ev = InputEvent {
        event_type: ev_type as u8,
        modifiers,
        key_code,
        mouse_button: 0,
        wheel_delta: 0,
        _reserved: [0; 3],
        mouse_x: 0,
        mouse_y: 0,
        timestamp: crate::interrupts::get_tick(),
        _padding: [0; 8],
    };

    deliver_event_to_pid(focused_pid, ev);

    if pressed {
        let mut ui_action = UiAction::None;

        // 1. Terminal.app
        let is_term = {
            let mut instances = crate::terminal_app::TERMINAL_INSTANCES.lock();
            if let Some(term_state) = instances.get_mut(&focused_win_id) {
                term_state.handle_key_input(key_code, pressed);
                if term_state.pending_close {
                    ui_action = UiAction::RequestClose(focused_pid, focused_win_id);
                } else {
                    ui_action = UiAction::RedrawWindow(focused_win_id);
                }
                true
            } else {
                false
            }
        };

        // 2. Editor.app
        let is_editor = if !is_term {
            let mut editors = crate::editor_app::EDITOR_INSTANCES.lock();
            if let Some(editor_state) = editors.get_mut(&focused_win_id) {
                editor_state.handle_key_input(key_code, pressed);
                if let Some((surf_ptr, rw, rh)) = crate::surface::get_surface_render_target(focused_surf_id, focused_pid, focused_win_w, focused_win_h) {
                    editor_state.render_to_surface(surf_ptr, rw, rh);
                }
                if editor_state.pending_close {
                    ui_action = UiAction::DestroyWindow(focused_pid, focused_win_id);
                } else {
                    ui_action = UiAction::RedrawWindow(focused_win_id);
                }
                true
            } else {
                false
            }
        } else {
            false
        };

        // 3. Files.app
        let is_files = if !is_term && !is_editor {
            let mut files = crate::files_app::FILES_INSTANCES.lock();
            if let Some(files_state) = files.get_mut(&focused_win_id) {
                files_state.handle_key_input(key_code, pressed);
                if let Some((surf_ptr, rw, rh)) = crate::surface::get_surface_render_target(focused_surf_id, focused_pid, focused_win_w, focused_win_h) {
                    files_state.render_to_surface(surf_ptr, rw, rh);
                }
                ui_action = UiAction::RedrawWindow(focused_win_id);
                true
            } else {
                false
            }
        } else {
            false
        };

        // 4. Browser.app
        let is_browser = if !is_term && !is_editor && !is_files {
            let mut browsers = crate::browser_app::BROWSER_INSTANCES.lock();
            if let Some(browser_state) = browsers.get_mut(&focused_win_id) {
                let res = browser_state.handle_key_input(key_code, is_ctrl, is_shift);
                if res != crate::browser_app::BrowserKeyResult::Ignored {
                    if let Some((surf_ptr, rw, rh)) = crate::surface::get_surface_render_target(focused_surf_id, focused_pid, focused_win_w, focused_win_h) {
                        match res {
                            crate::browser_app::BrowserKeyResult::ToolbarChanged => {
                                browser_state.render_toolbar_only(surf_ptr, rw, rh);
                            }
                            crate::browser_app::BrowserKeyResult::FullPageChanged => {
                                browser_state.render_to_surface(surf_ptr, rw, rh);
                            }
                            _ => {}
                        }
                    }
                    ui_action = UiAction::RedrawWindow(focused_win_id);
                }
                true
            } else {
                false
            }
        } else {
            false
        };

        // 5. TaskMgr.app
        let is_taskmgr = if !is_term && !is_editor && !is_files && !is_browser {
            let mut taskmgrs = crate::taskmgr_app::TASKMGR_INSTANCES.lock();
            if let Some(tm_state) = taskmgrs.get_mut(&focused_win_id) {
                let res = tm_state.handle_key_input(key_code, pressed);
                match res {
                    crate::taskmgr_app::TaskMgrAction::Redraw => {
                        if let Some((surf_ptr, rw, rh)) = crate::surface::get_surface_render_target(focused_surf_id, focused_pid, focused_win_w, focused_win_h) {
                            tm_state.render_to_surface(surf_ptr, rw, rh);
                        }
                        ui_action = UiAction::RedrawWindow(focused_win_id);
                    }
                    crate::taskmgr_app::TaskMgrAction::TerminatePid(kpid) => {
                        ui_action = UiAction::TerminatePid(kpid);
                    }
                    crate::taskmgr_app::TaskMgrAction::None => {}
                }
                true
            } else {
                false
            }
        } else {
            false
        };

        // 6. Settings.app
        if !is_term && !is_editor && !is_files && !is_browser && !is_taskmgr {
            let mut settings = crate::settings_app::SETTINGS_INSTANCES.lock();
            if let Some(st_state) = settings.get_mut(&focused_win_id) {
                let changed = st_state.handle_key_input(key_code, pressed);
                if changed != crate::settings_app::SettingsAction::None {
                    if let Some((surf_ptr, rw, rh)) = crate::surface::get_surface_render_target(focused_surf_id, focused_pid, focused_win_w, focused_win_h) {
                        st_state.render_to_surface(surf_ptr, rw, rh);
                    }
                    ui_action = if changed == crate::settings_app::SettingsAction::ThemeChanged {
                        UiAction::ToggleTheme
                    } else { UiAction::RedrawWindow(focused_win_id) };
                }
            }
        }

        execute_ui_action(ui_action);
    }

    Some(focused_pid)
}

/// Pencere odaklanma veya yeniden boyutlandırma olayını iletir
pub fn notify_window_event(pid: u64, event_type: EventType, width: u32, height: u32) {
    let ev = InputEvent {
        event_type: event_type as u8,
        modifiers: 0,
        key_code: 0,
        mouse_button: 0,
        wheel_delta: 0,
        _reserved: [0; 3],
        mouse_x: width as i32,
        mouse_y: height as i32,
        timestamp: crate::interrupts::get_tick(),
        _padding: [0; 8],
    };
    deliver_event_to_pid(pid, ev);
}

pub use spark_abi::input::{
    InputEvent as AbiInputEvent, InputRequest, InputResponse,
    INPUT_OP_REGISTER_CLIENT, INPUT_OP_POLL_EVENT, INPUT_OP_SEND_EVENT, INPUT_OP_SET_FOCUS,
    EVENT_KEY_DOWN, EVENT_KEY_UP, EVENT_MOUSE_MOVE, EVENT_MOUSE_DOWN, EVENT_MOUSE_UP, EVENT_MOUSE_SCROLL,
};

/// Ring-3 Girdi Servisi IPC Dağıtıcısı (kimlik doğrulamalı)
pub fn dispatch_input_request_for_caller(caller_pid: u64, req: &InputRequest) -> InputResponse {
    if caller_pid != req.client_pid {
        return InputResponse::err(spark_abi::errno::EPERM as u32);
    }

    match req.opcode {
        INPUT_OP_POLL_EVENT => {
            let mut queues = INPUT_QUEUES.lock();
            if let Some(queue) = queues.get_mut(&caller_pid) {
                if let Some(ev) = queue.pop() {
                    let abi_ev = AbiInputEvent {
                        kind: ev.event_type as u32,
                        keycode: ev.key_code as u32,
                        modifiers: ev.modifiers as u32,
                        mouse_x: ev.mouse_x,
                        mouse_y: ev.mouse_y,
                        buttons: ev.mouse_button as u32,
                        timestamp_ms: ev.timestamp,
                    };
                    let pending = u32::try_from(queue.len()).unwrap_or(u32::MAX);
                    return InputResponse::ok(abi_ev, pending);
                }
            }
            InputResponse::empty_queue()
        }
        INPUT_OP_SEND_EVENT => {
            let kernel_ev = InputEvent {
                event_type: req.event.kind as u8,
                modifiers: req.event.modifiers as u8,
                key_code: req.event.keycode as u8,
                mouse_button: req.event.buttons as u8,
                wheel_delta: 0,
                _reserved: [0; 3],
                mouse_x: req.event.mouse_x,
                mouse_y: req.event.mouse_y,
                timestamp: req.event.timestamp_ms,
                _padding: [0; 8],
            };
            deliver_event_to_pid(caller_pid, kernel_ev);
            InputResponse::ok(req.event, 0)
        }
        _ => InputResponse::err(spark_abi::errno::ENOSYS as u32),
    }
}

/// Ring-3 Girdi Servisi IPC Dağıtıcısı (Faz 5.2)
///
/// Eski çağırıcılar için ince sarmalayıcı; yeni IPC yolları
/// `dispatch_input_request_for_caller` kullanmalıdır.
pub fn dispatch_input_request(req: &InputRequest) -> InputResponse {
    dispatch_input_request_for_caller(req.client_pid, req)
}

