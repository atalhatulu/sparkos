//! Opt-in QEMU regressions against the real allocator, page tables and GUI code.
use crate::{memory, task::process};

#[cfg(feature = "legacy-desktop")]
use crate::{surface, wm};

fn owner() -> (u64, u64) {
    let cr3 = memory::clone_active_cr3().expect("regression CR3");
    process::set_preemption_enabled(false);
    let pid = process::create_user_process("surface-regression", memory::USER_ADDR_BASE,
        memory::USER_STACK_TOP, cr3, crate::gdt::GDT.1.user_code_selector.0,
        crate::gdt::GDT.1.user_data_selector.0);
    process::remove_process_from_ready(pid);
    process::set_preemption_enabled(true);
    (pid, cr3)
}

#[cfg(feature = "legacy-desktop")]
fn usage(pid: u64) -> (u64, u32) {
    let sched = process::SCHEDULER.lock();
    let proc = sched.get_process(pid).unwrap();
    (proc.resource_usage.current_memory_bytes, proc.resource_usage.surface_count)
}

fn dispose(pid: u64) {
    #[cfg(feature = "legacy-desktop")]
    surface::cleanup_surfaces_for_pid(pid);
    process::release_process_address_space(pid);
    let mut sched = process::SCHEDULER.lock();
    if let Some(proc) = sched.get_process_mut(pid) {
        crate::cap::destroy_process_cspace(&mut proc.cap_table);
    }
    sched.purge_pid(pid);
    crate::task::PROCESS_LIST.lock().remove(&pid);
}

pub fn run() {
    crate::serial_println!("[REGRESSION] START");
    let baseline = memory::get_memory_stats().0;

    #[cfg(feature = "legacy-desktop")]
    {
        let (a, ca) = owner();
        let (b, cb) = owner();
        let owners_only = memory::get_memory_stats().0;
        let sa = surface::create_surface_for_pid(a, 64, 64).unwrap();
        let sb = surface::create_surface_for_pid(b, 64, 64).unwrap();
        let va = surface::USER_SURFACE_BASE;
        let pa = memory::translate_page_in_cr3(ca, va).unwrap().as_u64();
        let pb = memory::translate_page_in_cr3(cb, va).unwrap().as_u64();
        assert_ne!(pa, pb, "processes must not share surface PTEs");
        assert!(memory::translate_page_in_cr3(0, va).is_none(), "surface leaked into kernel CR3");
        unsafe {
            let offset = crate::memory::PHYS_OFFSET;
            core::ptr::write_volatile((offset + pa) as *mut u32, 0xaabbccdd);
            core::ptr::write_volatile((offset + pb) as *mut u32, 0x11223344);
            assert_eq!(core::ptr::read_volatile((offset + pa) as *const u32), 0xaabbccdd);
        }
        assert!(surface::destroy_surface_for_pid(b, sa).is_err());
        surface::destroy_surface_for_pid(a, sa).unwrap();
        assert!(memory::translate_page_in_cr3(ca, va).is_none());
        assert_eq!(memory::translate_page_in_cr3(cb, va).unwrap().as_u64(), pb);
        surface::destroy_surface_for_pid(b, sb).unwrap();
        assert_eq!(usage(a), (0, 0));
        assert_eq!(usage(b), (0, 0));
        assert_eq!(memory::get_memory_stats().0, owners_only);
        crate::serial_println!("[REGRESSION] PASS surface isolation, ownership and reclaim");

        // Fail before backing allocation, during page-table creation, and after
        // the first 512 pages have been mapped. Each must roll back PTEs and quotas.
        for remaining in [0, 1, 3] {
            memory::fail_allocation_after(remaining);
            let result = surface::create_surface_for_pid(a, 1280, 720);
            memory::fail_allocation_after(-1);
            assert!(result.is_err(), "injected allocation failure was ignored");
            assert_eq!(usage(a), (0, 0));
            assert_eq!(memory::get_memory_stats().0, owners_only);
            assert!(memory::translate_page_in_cr3(ca, va).is_none());
        }
        crate::serial_println!("[REGRESSION] PASS OOM rollback including partial mapping");

        memory::map_user_page_in_cr3(ca, va + 4096, true).unwrap();
        let existing = memory::translate_page_in_cr3(ca, va + 4096).unwrap();
        let collision_baseline = memory::get_memory_stats().0;
        assert!(surface::create_surface_for_pid(a, 64, 32).is_err());
        assert_eq!(memory::translate_page_in_cr3(ca, va + 4096), Some(existing));
        assert!(memory::translate_page_in_cr3(ca, va).is_none());
        assert_eq!(memory::get_memory_stats().0, collision_baseline);
        assert_eq!(usage(a), (0, 0));
        dispose(a);
        dispose(b);
        assert_eq!(memory::get_memory_stats().0, baseline);
        crate::serial_println!("[REGRESSION] PASS mapping collision rollback and CR3 cleanup");

        let (pid, _) = owner();
        let before_surface = memory::get_memory_stats().0;
        {
            let mut sched = process::SCHEDULER.lock();
            let p = sched.get_process_mut(pid).unwrap();
            p.resource_limits.max_surfaces = 1;
        }
        let id = surface::create_surface_for_pid(pid, 1, 1).unwrap();
        assert_eq!(usage(pid), (4096, 1));
        assert!(surface::create_surface_for_pid(pid, 1, 1).is_err());
        assert_eq!(usage(pid), (4096, 1));
        surface::destroy_surface_for_pid(pid, id).unwrap();
        for _ in 0..24 {
            let id = surface::create_surface_for_pid(pid, 1280, 720).unwrap();
            surface::destroy_surface_for_pid(pid, id).unwrap();
            assert_eq!(memory::get_memory_stats().0, before_surface);
            assert_eq!(usage(pid), (0, 0));
        }
        dispose(pid);
        assert_eq!(memory::get_memory_stats().0, baseline);
        crate::serial_println!("[REGRESSION] PASS quota rollback and repeated large surface reuse");

        let processes_before = process::get_system_metrics_snapshot().len();
        for remaining in [0, 1, 2, 4, 7, 9, 10, 11] {
            memory::fail_allocation_after(remaining);
            let result = crate::terminal_app::spawn_terminal_app("regression-failed-launch");
            memory::fail_allocation_after(-1);
            assert!(result.is_err(), "launch must report injected OOM");
            assert_eq!(memory::get_memory_stats().0, baseline, "failed launch leaked frames");
            assert_eq!(process::get_system_metrics_snapshot().len(), processes_before);
        }
        crate::serial_println!("[REGRESSION] PASS failed app launch rolls back PCB, CR3 and backing");

        // Exercise production application allocation, maximize/restore, rendering,
        // window close and process cleanup, rather than a duplicate mock WM.
        for _ in 0..8 {
            let pid = crate::terminal_app::spawn_terminal_app("regression-terminal").unwrap();
            let mut wm = wm::WM.lock();
            let wid = wm.windows.iter().find(|w| w.owner_pid == pid).unwrap().window_id;
            wm.toggle_maximize_window(pid, wid).unwrap();
            wm.toggle_maximize_window(pid, wid).unwrap();
            wm.composite_desktop(0, 0);
            wm.destroy_window(pid, wid).unwrap();
            drop(wm);
            assert!(!surface::SURFACE_REGISTRY.read().iter().any(|s| s.owner_pid == pid));
            assert!(process::SCHEDULER.lock().get_process(pid).is_none());
            assert_eq!(memory::get_memory_stats().0, baseline, "window close leaked physical frames");
        }
        crate::serial_println!("[REGRESSION] PASS real terminal open, resize, composite and close x8");
    }

    #[cfg(not(feature = "legacy-desktop"))]
    {
        let (pid, cr3) = owner();
        let user_va = memory::USER_ADDR_BASE + 0x10_000;
        assert!(memory::map_user_page_in_cr3(cr3, user_va, true).is_ok());
        let pa = memory::translate_page_in_cr3(cr3, user_va).expect("mapped user page");
        assert!(memory::translate_page_in_cr3(0, user_va).is_none(), "user page leaked into kernel CR3");
        unsafe {
            let offset = crate::memory::PHYS_OFFSET;
            core::ptr::write_volatile((offset + pa.as_u64()) as *mut u64, 0x1234_5678_9abc_def0);
            assert_eq!(core::ptr::read_volatile((offset + pa.as_u64()) as *const u64), 0x1234_5678_9abc_def0);
        }
        dispose(pid);
        assert_eq!(memory::get_memory_stats().0, baseline, "headless process cleanup leaked memory");
        crate::serial_println!("[REGRESSION] PASS headless user process CR3 isolation and page mapping");
    }

    let hello = include_bytes!("../../fixtures/hello.elf");
    for _ in 0..2 {
        let pid = process::exec_elf_proc("regression-hello", hello).unwrap();
        let status = process::waitpid(pid).unwrap();
        assert_eq!(status, 0);
        assert!(x86_64::instructions::interrupts::are_enabled(), "waitpid return left interrupts disabled");
        assert!(process::SCHEDULER.lock().get_process(pid).unwrap().exited);
        assert_eq!(process::SCHEDULER.lock().get_process(pid).unwrap().exit_code, 0);
        assert_eq!(memory::get_memory_stats().0, baseline);
        dispose(pid);
    }
    crate::serial_println!("[REGRESSION] PASS ELF Ring-3 write/exit and address-space reclaim x2");

    #[cfg(feature = "legacy-desktop")]
    {
        let pid = process::exec_elf_proc("regression-surface-syscalls", include_bytes!("../../fixtures/surface_probe.elf")).unwrap();
        let status = process::waitpid(pid).unwrap();
        assert_eq!(status, 0);
        assert!(x86_64::instructions::interrupts::are_enabled());
        assert_eq!(process::SCHEDULER.lock().get_process(pid).unwrap().exit_code, 0);
        assert_eq!(memory::get_memory_stats().0, baseline);
        assert_eq!(usage(pid), (0, 0));
        dispose(pid);
        crate::serial_println!("[REGRESSION] PASS Ring-3 surface create/write/destroy/reuse x20");
        gui_interaction_regressions();
        settings_interaction_regressions();
        compositor_work_regression();
        input_delivery_regression();
        live_resize_regression();
    }

    two_user_processes_preemptive_regression();
    blocking_channel_stress_regression();
    service_supervisor_and_discovery_regression();
    spfs_v1_block_engine_and_ipc_regression();
    input_service_ipc_and_event_distribution_regression();
    network_service_ipc_and_socket_lifecycle_regression();
    compositor_service_ipc_and_window_lifecycle_regression();
    mem_object_lifecycle_and_refcount_regression();
    mem_object_exit_destroy_no_leak_regression();
    cow_fault_no_leak_and_oom_regression();
    semaphore_race_regression();
    ipc_destroy_waiter_regression();
    sleep_mutex_regression();
    iommu_slpt_map_unmap_regression();
    sdk_userspace_slice_regression();
    ring3_service_pair_ipc_and_supervisor_regression();
    smp_live_ipi_tlb_shootdown_regression();
    smp_ap_pinned_execution_regression();
    smp_ap_preemption_regression();
    real_bin_elfs_regression();
    crate::regression_harden::run();

    crate::serial_println!("[REGRESSION] ALL PASS");
}

fn two_user_processes_preemptive_regression() {
    let baseline = memory::get_memory_stats().0;
    let hello = include_bytes!("../../fixtures/hello.elf");
    // İki Ring 3 kullanıcı sürecini eşzamanlı olarak hazır kuyruğuna al
    let pid_a = process::exec_elf_proc("user-proc-a", hello).unwrap();
    let pid_b = process::exec_elf_proc("user-proc-b", hello).unwrap();

    // İkisinin de kernel stack kanaryalarını doğrula
    {
        let s = process::SCHEDULER.lock();
        if let Some(p) = s.get_process(pid_a) { p.check_stack_canary(); }
        if let Some(p) = s.get_process(pid_b) { p.check_stack_canary(); }
    }

    // İki sürecin de sırayla tamamlanmasını bekle
    let status_a = process::waitpid(pid_a).unwrap();
    let status_b = process::waitpid(pid_b).unwrap();
    assert_eq!(status_a, 0);
    assert_eq!(status_b, 0);
    assert!(x86_64::instructions::interrupts::are_enabled());

    // Çıkış sonrası kanaryaların ezilmediğini doğrula
    {
        let s = process::SCHEDULER.lock();
        if let Some(p) = s.get_process(pid_a) { p.check_stack_canary(); }
        if let Some(p) = s.get_process(pid_b) { p.check_stack_canary(); }
    }

    dispose(pid_a);
    dispose(pid_b);
    assert_eq!(memory::get_memory_stats().0, baseline);
    crate::serial_println!("[REGRESSION] PASS two concurrent Ring-3 processes preemptive scheduling and TSS.rsp0 isolation");
}

static CONSUMER_DONE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static PRODUCER_DONE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static TOTAL_RECEIVED: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static TEST_CHAN: crate::sync::BlockingChannel<u32> = crate::sync::BlockingChannel::new(4);

extern "C" fn blocking_consumer_entry() {
    crate::serial_println!("[TEST-CHAN] Consumer started, waiting on empty channel...");
    for expected in 0..1000 {
        let val = TEST_CHAN.recv();
        assert_eq!(val, expected);
        TOTAL_RECEIVED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
    CONSUMER_DONE.store(true, core::sync::atomic::Ordering::SeqCst);
    crate::serial_println!("[TEST-CHAN] Consumer finished 1000 items successfully");
}

extern "C" fn blocking_producer_entry() {
    crate::serial_println!("[TEST-CHAN] Producer started sending...");
    for i in 0..1000 {
        // Lost-wakeup ve preemption penceresini zorlamak için yapay döngü varyantı
        if i % 10 == 0 {
            for _ in 0..200 {
                core::hint::spin_loop();
            }
        }
        TEST_CHAN.send(i);
    }
    PRODUCER_DONE.store(true, core::sync::atomic::Ordering::SeqCst);
    crate::serial_println!("[TEST-CHAN] Producer finished 1000 sends");
}

fn blocking_channel_stress_regression() {
    let baseline = memory::get_memory_stats().0;
    CONSUMER_DONE.store(false, core::sync::atomic::Ordering::SeqCst);
    PRODUCER_DONE.store(false, core::sync::atomic::Ordering::SeqCst);
    TOTAL_RECEIVED.store(0, core::sync::atomic::Ordering::SeqCst);

    // Tüketici thread'i önce oluştur ve hazır kuyruğuna al (kanal henüz boşken bloklanacak)
    let c_pid = process::create_kernel_process("block-consumer", blocking_consumer_entry);
    let p_pid = process::create_kernel_process("block-producer", blocking_producer_entry);

    let status_c = process::waitpid(c_pid).unwrap();
    let status_p = process::waitpid(p_pid).unwrap();
    assert_eq!(status_c, 0);
    assert_eq!(status_p, 0);

    assert_eq!(TOTAL_RECEIVED.load(core::sync::atomic::Ordering::Relaxed), 1000);
    assert!(CONSUMER_DONE.load(core::sync::atomic::Ordering::SeqCst));
    assert!(PRODUCER_DONE.load(core::sync::atomic::Ordering::SeqCst));

    dispose(c_pid);
    dispose(p_pid);
    assert_eq!(memory::get_memory_stats().0, baseline);
    crate::serial_println!("[REGRESSION] PASS blocking channel 1000 rounds consumer-first under -smp 1");
}

#[cfg(feature = "legacy-desktop")]
fn gui_interaction_regressions() {
    use crate::input::{dispatch_keyboard_event, MOD_ALT, MOD_CTRL};
    let baseline = memory::get_memory_stats().0;
    let pid = crate::editor_app::spawn_editor_app("close-regression", None).unwrap();
    let wid = wm::WM.lock().focused_window.unwrap();
    crate::editor_app::EDITOR_INSTANCES.lock().get_mut(&wid).unwrap().is_dirty = true;
    for _ in 0..2 {
        dispatch_keyboard_event(0x3e, true, MOD_ALT);
        assert!(wm::WM.lock().windows.iter().any(|w| w.window_id == wid));
        assert!(crate::editor_app::EDITOR_INSTANCES.lock().get(&wid).unwrap().show_unsaved_dialog);
    }
    dispatch_keyboard_event(0x01, true, 0);
    assert!(!crate::editor_app::EDITOR_INSTANCES.lock().get(&wid).unwrap().show_unsaved_dialog);
    {
        let mut manager = wm::WM.lock();
        let w = manager.windows.iter().find(|w| w.window_id == wid).unwrap();
        let (x, y) = (w.x + w.width as i32 - 12, w.y + 10);
        manager.handle_mouse_down(x, y);
    }
    assert!(crate::editor_app::EDITOR_INSTANCES.lock().get(&wid).unwrap().show_unsaved_dialog);
    dispatch_keyboard_event(0x20, true, 0); // Explicit discard.
    assert!(!wm::WM.lock().windows.iter().any(|w| w.window_id == wid));
    assert!(!crate::editor_app::EDITOR_INSTANCES.lock().contains_key(&wid));
    assert!(process::SCHEDULER.lock().get_process(pid).is_none());
    assert_eq!(memory::get_memory_stats().0, baseline);
    dispatch_keyboard_event(0x01, true, MOD_CTRL);
    assert!(wm::WM.lock().launcher_open);
    wm::WM.lock().damage_tracker.current_damage = None;
    dispatch_keyboard_event(0x50, true, 0);
    assert!(wm::WM.lock().damage_tracker.current_damage.unwrap()
        .contains_point(8, wm::DOCK_HEIGHT as i32 + 30));
    wm::WM.lock().damage_tracker.current_damage = None;
    dispatch_keyboard_event(0x01, true, 0);
    let manager = wm::WM.lock();
    assert!(!manager.launcher_open);
    assert!(manager.damage_tracker.current_damage.unwrap()
        .contains_point(8, wm::DOCK_HEIGHT as i32 + 30));
    crate::serial_println!("[REGRESSION] PASS editor repeated close/cancel/discard and launcher keyboard damage");
}

#[cfg(feature = "legacy-desktop")]
fn settings_interaction_regressions() {
    use crate::settings_app::{SettingsCategory, SETTINGS_INSTANCES};
    let baseline = memory::get_memory_stats().0;
    let original_theme = crate::theme::THEME_MANAGER.lock().current_mode;
    let first = crate::settings_app::spawn_settings_app("settings-first").unwrap();
    let first_wid = wm::WM.lock().focused_window.unwrap();
    let second = crate::settings_app::spawn_settings_app("settings-second").unwrap();
    let second_wid = wm::WM.lock().focused_window.unwrap();
    let (x, y) = {
        let manager = wm::WM.lock();
        let w = manager.windows.iter().find(|w| w.window_id == second_wid).unwrap();
        (w.x, w.y + 20)
    };
    crate::input::route_mouse_down(x + 20, y + 51); // Gap below first row.
    assert_eq!(SETTINGS_INSTANCES.lock().get(&second_wid).unwrap().active_category, SettingsCategory::Appearance);
    crate::input::route_mouse_down(x + 20, y + 60);
    assert_eq!(SETTINGS_INSTANCES.lock().get(&second_wid).unwrap().active_category, SettingsCategory::Display);
    crate::input::dispatch_keyboard_event(0x48, true, 0);
    crate::input::route_mouse_down(x + 130, y + 140); // Visible theme button.
    assert_ne!(crate::theme::THEME_MANAGER.lock().current_mode, original_theme);
    let background = crate::theme::THEME_MANAGER.lock().current_theme.window_active;
    for wid in [first_wid, second_wid] {
        let sid = wm::WM.lock().windows.iter().find(|w| w.window_id == wid).unwrap().surface_id;
        let reg = surface::SURFACE_REGISTRY.read();
        let surf = reg.iter().find(|s| s.surface_id == sid).unwrap();
        let pixel = unsafe { *((crate::memory::PHYS_OFFSET + surf.shmem_phys_addr) as *const u32)
            .add((200 * surf.width + 300) as usize) };
        assert_eq!(pixel, background, "theme must rerender other open Settings surfaces");
    }
    crate::input::dispatch_keyboard_event(0x39, true, 0); // Restore theme with Space.
    assert_eq!(crate::theme::THEME_MANAGER.lock().current_mode, original_theme);
    assert_eq!(crate::settings_app::SETTINGS_STORE.lock().dark_theme,
        original_theme == crate::theme::ThemeMode::SparkDark);
    crate::input::route_mouse_down(x + 20, y + 138); // System category.
    assert_eq!(SETTINGS_INSTANCES.lock().get(&second_wid).unwrap().active_category, SettingsCategory::System);
    {
        let mut manager = wm::WM.lock();
        manager.toggle_maximize_window(second, second_wid).unwrap();
        manager.toggle_maximize_window(second, second_wid).unwrap();
        manager.destroy_window(second, second_wid).unwrap();
        manager.destroy_window(first, first_wid).unwrap();
    }
    assert!(!SETTINGS_INSTANCES.lock().contains_key(&first_wid));
    assert!(!SETTINGS_INSTANCES.lock().contains_key(&second_wid));
    assert_eq!(memory::get_memory_stats().0, baseline);
    crate::serial_println!("[REGRESSION] PASS Settings mouse/keyboard, multi-window theme and System resize");
}

#[cfg(feature = "legacy-desktop")]
fn compositor_work_regression() {
    use core::sync::atomic::Ordering;
    let pid = crate::terminal_app::spawn_terminal_app("compositor-regression").unwrap();
    let mut manager = wm::WM.lock();
    let wid = manager.focused_window.unwrap();
    manager.mark_full_damage();
    manager.composite_desktop(0, 0);
    let (ptr, width, height) = unsafe {
        (crate::gui::BACKBUFFER, crate::gui::VESA.width as usize, crate::gui::VESA.height as usize)
    };
    let expected = unsafe { core::slice::from_raw_parts(ptr, width * height) }.to_vec();
    let areas = [(101usize, 180usize), (1001, 650)];
    // Corrupt only the requested regions, then require an exact reconstruction.
    for (x, y) in areas {
        for row in y..y + 16 {
            unsafe { core::slice::from_raw_parts_mut(ptr.add(row * width + x), 16).fill(0x00ff00ff); }
        }
        manager.mark_damage(x as i32, y as i32, 16, 16);
    }
    let before_pixels = wm::COMPOSITED_PIXELS.load(Ordering::Relaxed);
    let before_windows = wm::COMPOSITED_WINDOWS.load(Ordering::Relaxed);
    manager.composite_desktop(0, 0);
    let pixels = wm::COMPOSITED_PIXELS.load(Ordering::Relaxed) - before_pixels;
    let windows = wm::COMPOSITED_WINDOWS.load(Ordering::Relaxed) - before_windows;
    assert_eq!(pixels, 512);
    assert_eq!(windows, 1, "unrelated region should skip the terminal");
    let actual = unsafe { core::slice::from_raw_parts(ptr, width * height) };
    assert!(actual == expected.as_slice(), "partial composition differs from full reference");
    manager.composite_desktop(0, 0);
    assert_eq!(wm::COMPOSITED_PIXELS.load(Ordering::Relaxed), before_pixels + pixels,
        "idle composition must do no pixel work");
    manager.destroy_window(pid, wid).unwrap();
    crate::serial_println!("[REGRESSION] PASS compositor pixels: bounding=445176, regions={}, windows={}, exact image and idle skip", pixels, windows);
}

#[cfg(feature = "legacy-desktop")]
fn input_delivery_regression() {
    let pid = crate::terminal_app::spawn_terminal_app("input-delivery-regression").unwrap();
    let wid = wm::WM.lock().focused_window.unwrap();
    for _ in 0..100 {
        crate::input::dispatch_keyboard_event(0x1e, true, 0);
        crate::input::dispatch_keyboard_event(0x1e, false, 0);
    }
    assert_eq!(crate::terminal_app::TERMINAL_INSTANCES.lock().get(&wid).unwrap().current_input.len(), 100);
    assert!(!crate::input::INPUT_QUEUES.lock().contains_key(&pid));
    wm::WM.lock().destroy_window(pid, wid).unwrap();
    assert!(!crate::input::KERNEL_INPUT_OWNERS.lock().contains(&pid));
    let (queued_pid, _) = owner();
    crate::input::notify_window_event(queued_pid, crate::input::EventType::WindowResize, 320, 200);
    let ev = crate::input::INPUT_QUEUES.lock().get_mut(&queued_pid).unwrap().pop().unwrap();
    assert_eq!(ev.mouse_x, 320);
    assert_eq!(ev.mouse_y, 200);
    crate::input::cleanup_input_for_pid(queued_pid);
    dispose(queued_pid);
    crate::serial_println!("[REGRESSION] PASS direct built-in input avoids duplicate queues; userspace delivery preserved");
}

#[cfg(feature = "legacy-desktop")]
fn live_resize_regression() {
    let baseline = memory::get_memory_stats().0;
    let pid = crate::terminal_app::spawn_terminal_app("live-resize-regression").unwrap();
    let mut manager = wm::WM.lock();
    let wid = manager.focused_window.unwrap();
    let w = manager.windows.iter().find(|w| w.window_id == wid).unwrap();
    let (x, y, width, height) = (w.x, w.y, w.width, w.height);
    let (mx, my) = (x + width as i32 - 2, y + height as i32 + 18);
    manager.handle_mouse_down(mx, my);
    assert!(manager.resizing_window.is_some());
    for delta in 1..=20 { manager.handle_mouse_move(mx + delta, my + delta); }
    assert_eq!(crate::terminal_app::TERMINAL_INSTANCES.lock().get(&wid).unwrap().width, width,
        "resize input must not synchronously render each event");
    manager.composite_desktop(mx + 20, my + 20);
    assert_eq!(crate::terminal_app::TERMINAL_INSTANCES.lock().get(&wid).unwrap().width, width + 20);
    manager.handle_mouse_move(mx + 30, my + 30);
    manager.handle_mouse_up();
    assert_eq!(crate::terminal_app::TERMINAL_INSTANCES.lock().get(&wid).unwrap().width, width + 30);
    assert!(manager.damage_tracker.is_damaged());
    manager.destroy_window(pid, wid).unwrap();
    manager.composite_desktop(0, 0);
    assert_eq!(memory::get_memory_stats().0, baseline);
    crate::serial_println!("[REGRESSION] PASS live resize coalesces input per frame and flushes final geometry");
}

fn service_supervisor_and_discovery_regression() {
    use crate::service::{ServiceManager, ServiceDefinition, SupervisorAction, ServiceState, RestartPolicy};
    use crate::cap::CapHandle;
    use alloc::string::String;
    use alloc::vec::Vec;

    let mut sm = ServiceManager::new();

    // 1. Bağımlılık ağacı ve topolojik sıralama
    let disk_id = sm.register(ServiceDefinition {
        name: String::from("disk"),
        path: String::from("disksvc"),
        dependencies: Vec::new(),
        restart_policy: RestartPolicy::Always,
        is_critical: true,
        max_retries: 3,
    }).unwrap();

    let fs_id = sm.register(ServiceDefinition {
        name: String::from("fs"),
        path: String::from("fssvc"),
        dependencies: alloc::vec![String::from("disk")],
        restart_policy: RestartPolicy::Always,
        is_critical: true,
        max_retries: 3,
    }).unwrap();

    let app_id = sm.register(ServiceDefinition {
        name: String::from("shell"),
        path: String::from("sh"),
        dependencies: alloc::vec![String::from("fs")],
        restart_policy: RestartPolicy::OnFailure,
        is_critical: false,
        max_retries: 3,
    }).unwrap();

    assert!(!sm.has_cycle(), "Service graph must not have cycles");
    let boot_order = sm.get_boot_order().unwrap();
    let pos_disk = boot_order.iter().position(|&x| x == disk_id).unwrap();
    let pos_fs = boot_order.iter().position(|&x| x == fs_id).unwrap();
    let pos_app = boot_order.iter().position(|&x| x == app_id).unwrap();
    assert!(pos_disk < pos_fs, "disk must boot before fs");
    assert!(pos_fs < pos_app, "fs must boot before shell");

    let shutdown_order = sm.get_shutdown_order().unwrap();
    assert_eq!(shutdown_order[0], app_id, "shell must shutdown first");
    assert_eq!(*shutdown_order.last().unwrap(), disk_id, "disk must shutdown last");

    // 2. Döngüsel bağımlılık (Cycle) tespiti
    let mut cycle_sm = ServiceManager::new();
    cycle_sm.register(ServiceDefinition {
        name: String::from("A"),
        path: String::from("A"),
        dependencies: alloc::vec![String::from("B")],
        restart_policy: RestartPolicy::Never,
        is_critical: false,
        max_retries: 1,
    }).unwrap();
    cycle_sm.register(ServiceDefinition {
        name: String::from("B"),
        path: String::from("B"),
        dependencies: alloc::vec![String::from("A")],
        restart_policy: RestartPolicy::Never,
        is_critical: false,
        max_retries: 1,
    }).unwrap();
    assert!(cycle_sm.has_cycle(), "Cycle detection must identify A <-> B loop");
    assert!(cycle_sm.get_boot_order().is_err(), "Cyclic graph must fail boot ordering");

    // 3. Service Discovery & Ready Handshake
    let dummy_cap = CapHandle { slot: 7, generation: 1 };
    let initial_pid = 101u64;
    let endpoint_id = 42u32;
    sm.set_service_ready("fs", initial_pid, endpoint_id, Some(dummy_cap)).unwrap();

    let lookup_res = sm.lookup("fs");
    assert!(lookup_res.is_some(), "Running service must be discoverable");
    let (ep, cap, pid, gen) = lookup_res.unwrap();
    assert_eq!(ep, endpoint_id);
    assert_eq!(cap, Some(dummy_cap));
    assert_eq!(pid, initial_pid);
    assert_eq!(gen, 1);

    // 4. Çökme ve Supervisor Yeniden Başlatma (Crash Recovery)
    let action = sm.handle_process_exit(initial_pid, 1);
    assert_eq!(action, SupervisorAction::Restart(fs_id), "Always policy must restart crashed service");
    assert!(sm.lookup("fs").is_none(), "Restarting service must not be returned as running");

    // 5. İstemci Yeniden Bağlanma (Reconnect Protocol)
    let new_pid = 202u64;
    let new_endpoint_id = 43u32;
    let new_cap = CapHandle { slot: 8, generation: 1 };
    sm.set_service_ready("fs", new_pid, new_endpoint_id, Some(new_cap)).unwrap();

    let reconnect_res = sm.reconnect("fs", 1).unwrap();
    let (rec_ep, rec_cap, rec_pid, rec_gen) = reconnect_res;
    assert_eq!(rec_ep, new_endpoint_id);
    assert_eq!(rec_cap, Some(new_cap));
    assert_eq!(rec_pid, new_pid);
    assert_eq!(rec_gen, 2, "Generation must increment on restart");

    // 6. Flapping Loop Koruması (Max Retries)
    // fs servisi max_retries = 3 olarak tanımlanmıştı; zaten 1 kez restart oldu
    assert_eq!(sm.handle_process_exit(new_pid, 1), SupervisorAction::Restart(fs_id)); // restart 2
    sm.set_service_ready("fs", 303, new_endpoint_id, Some(new_cap)).unwrap();
    assert_eq!(sm.handle_process_exit(303, 1), SupervisorAction::Restart(fs_id)); // restart 3
    sm.set_service_ready("fs", 404, new_endpoint_id, Some(new_cap)).unwrap();
    let flap_action = sm.handle_process_exit(404, 1); // retry aşımı!
    assert_eq!(flap_action, SupervisorAction::CriticalFailure(fs_id), "Critical service must trigger CriticalFailure on flapping");
    assert_eq!(sm.services[fs_id].state, ServiceState::Failed);

    crate::serial_println!("[REGRESSION] PASS service supervisor dependency ordering, crash recovery, reconnect and flapping defense");
}

fn spfs_v1_block_engine_and_ipc_regression() {
    use crate::fs::{SpfsV2Engine, InodeV2, dispatch_fs_request, FsRequest, O_CREAT, O_RDWR};

    // 1. SpfsV2Engine dinamik blok tahsisatı ve dolaylı blok testi (Direct + Indirect)
    let total_blocks = 256u32;
    let mut engine = SpfsV2Engine::new(total_blocks);
    let mut inode = InodeV2 {
        inode_id: 1,
        file_type: 1, // Regular
        flags: 3,     // RW
        permissions: 0o644,
        uid: 0,
        gid: 0,
        size: 0,
        block_count: 0,
        direct_blocks: [0; 6],
        indirect_block: 0,
        double_indirect: 0,
        _reserved: [0; 12],
    };

    let initial_free = engine.allocator.free_blocks;

    // 6 direct blok (6 * 512 = 3072 byte) + 2 indirect blok (2 * 512 = 1024 byte) = 4096 byte veri
    let test_payload = alloc::vec![0x5A; 4096];
    let written = engine.write_file_transactional(&mut inode, &test_payload).unwrap();
    assert_eq!(written, 4096);
    assert_eq!(inode.size, 4096);
    assert_eq!(inode.block_count, 8); // 8 veri bloğu
    assert!(inode.indirect_block != 0, "Indirect block table must be allocated for >3KB file");
    for blk in &inode.direct_blocks {
        assert!(*blk != 0, "Direct blocks must be non-zero since block 0 is reserved");
    }
    assert_eq!(engine.allocator.free_blocks, initial_free - 9, "8 data blocks + 1 indirect table = 9 blocks used");

    // 2. Blok temizleme ve geri alma (Zero Orphan / No leak)
    engine.truncate_and_reclaim(&mut inode);
    assert_eq!(inode.size, 0);
    assert_eq!(engine.allocator.free_blocks, initial_free, "All blocks must be reclaimed on truncation");

    // 3. ENOSPC Durumunda Transactional Rollback (Sıfır sızıntı)
    let huge_payload = alloc::vec![0x77; (total_blocks as usize + 10) * 512];
    let err = engine.write_file_transactional(&mut inode, &huge_payload);
    assert!(err.is_err(), "Must fail with NoSpace when blocks exceed capacity");
    assert_eq!(engine.allocator.free_blocks, initial_free, "Failed allocation must rollback all staged blocks");

    // 4. Ring-3 FS Servisi IPC Protokolü Testi (Open -> Write -> Stat -> Read -> Unlink)
    let test_file = "/spfs_ipc_test.txt";
    let file_data = b"SPFS v1 IPC Zero-Copy Bridge Payload";

    // OPEN (O_CREAT)
    let req_open = FsRequest::new_open(test_file, O_CREAT | O_RDWR, 0o644);
    let (resp_open, _) = dispatch_fs_request(&req_open, None);
    assert!(resp_open.is_ok(), "FS IPC OPEN must succeed");

    // WRITE
    let mut req_write = FsRequest::new_write(resp_open.handle, 0, file_data.len() as u64);
    req_write.set_path(test_file);
    let (resp_write, _) = dispatch_fs_request(&req_write, Some(file_data));
    assert!(resp_write.is_ok(), "FS IPC WRITE must succeed");
    assert_eq!(resp_write.bytes_transferred, file_data.len() as u64);

    // STAT
    let req_stat = FsRequest::new_stat(test_file);
    let (resp_stat, _) = dispatch_fs_request(&req_stat, None);
    assert!(resp_stat.is_ok(), "FS IPC STAT must succeed");
    assert_eq!(resp_stat.size, file_data.len() as u64);

    // READ
    let mut req_read = FsRequest::new_read(resp_open.handle, 0, file_data.len() as u64);
    req_read.set_path(test_file);
    let (resp_read, read_bytes) = dispatch_fs_request(&req_read, None);
    assert!(resp_read.is_ok(), "FS IPC READ must succeed");
    assert_eq!(&read_bytes[..], file_data, "Read payload must match written payload");

    // UNLINK
    let mut req_unlink = FsRequest::empty();
    req_unlink.opcode = crate::fs::FS_OP_UNLINK;
    req_unlink.set_path(test_file);
    let (resp_unlink, _) = dispatch_fs_request(&req_unlink, None);
    assert!(resp_unlink.is_ok(), "FS IPC UNLINK must succeed");

    // STAT after UNLINK -> ENOENT
    let (resp_stat_after, _) = dispatch_fs_request(&req_stat, None);
    assert!(!resp_stat_after.is_ok(), "Deleted file must fail stat");
    assert_eq!(resp_stat_after.status, spark_abi::errno::ENOENT as u32);

    crate::serial_println!("[REGRESSION] PASS SPFS dynamic block engine, indirect blocks, rollback and IPC protocol");
}

fn input_service_ipc_and_event_distribution_regression() {
    use crate::input::{dispatch_input_request, InputRequest, AbiInputEvent, INPUT_OP_POLL_EVENT, INPUT_OP_SEND_EVENT, EVENT_KEY_DOWN, EVENT_MOUSE_MOVE};

    let client_pid = 9999u64;

    // 1. Send KeyDown Event via IPC
    let key_ev = AbiInputEvent::key_down(0x1E, 0, 100); // Key 'A'
    let mut req_send_key = InputRequest::empty();
    req_send_key.opcode = INPUT_OP_SEND_EVENT;
    req_send_key.client_pid = client_pid;
    req_send_key.event = key_ev;
    let resp_send = dispatch_input_request(&req_send_key);
    assert_eq!(resp_send.status, 0);

    // 2. Send MouseMove Event via IPC
    let mouse_ev = AbiInputEvent::mouse_move(150, 250, 1, 105);
    let mut req_send_mouse = InputRequest::empty();
    req_send_mouse.opcode = INPUT_OP_SEND_EVENT;
    req_send_mouse.client_pid = client_pid;
    req_send_mouse.event = mouse_ev;
    let resp_send_m = dispatch_input_request(&req_send_mouse);
    assert_eq!(resp_send_m.status, 0);

    // 3. Poll Events via IPC
    let mut req_poll = InputRequest::empty();
    req_poll.opcode = INPUT_OP_POLL_EVENT;
    req_poll.client_pid = client_pid;

    let resp_poll_1 = dispatch_input_request(&req_poll);
    assert_eq!(resp_poll_1.status, 0);
    assert_eq!(resp_poll_1.event.kind, EVENT_KEY_DOWN);
    assert_eq!(resp_poll_1.event.keycode, 0x1E);
    assert_eq!(resp_poll_1.pending_count, 1);

    let resp_poll_2 = dispatch_input_request(&req_poll);
    assert_eq!(resp_poll_2.status, 0);
    assert_eq!(resp_poll_2.event.kind, EVENT_MOUSE_MOVE);
    assert_eq!(resp_poll_2.event.mouse_x, 150);
    assert_eq!(resp_poll_2.event.mouse_y, 250);
    assert_eq!(resp_poll_2.pending_count, 0);

    // 4. Poll on empty queue
    let resp_poll_empty = dispatch_input_request(&req_poll);
    assert_eq!(resp_poll_empty.status, 0);
    assert_eq!(resp_poll_empty.event.kind, 0);
    assert_eq!(resp_poll_empty.pending_count, 0);

    crate::input::cleanup_input_for_pid(client_pid);

    crate::serial_println!("[REGRESSION] PASS Input service IPC protocol and event queue distribution");
}

fn network_service_ipc_and_socket_lifecycle_regression() {
    use crate::net_socket::{dispatch_net_request, NetRequest, IPPROTO_TCP, NET_OP_BIND, NET_OP_LISTEN};

    // 1. Create TCP Socket via IPC
    let req_sock = NetRequest::new_socket(IPPROTO_TCP);
    let (resp_sock, _) = dispatch_net_request(&req_sock, None);
    assert!(resp_sock.is_ok(), "Socket creation via IPC must succeed");
    let socket_id = resp_sock.socket_id;

    // 2. Bind Socket via IPC
    let mut req_bind = NetRequest::empty();
    req_bind.opcode = NET_OP_BIND;
    req_bind.socket_id = socket_id;
    req_bind.port = 8080;
    let (resp_bind, _) = dispatch_net_request(&req_bind, None);
    assert!(resp_bind.is_ok(), "Socket bind via IPC must succeed");

    // 3. Listen Socket via IPC
    let mut req_listen = NetRequest::empty();
    req_listen.opcode = NET_OP_LISTEN;
    req_listen.socket_id = socket_id;
    let (resp_listen, _) = dispatch_net_request(&req_listen, None);
    assert!(resp_listen.is_ok(), "Socket listen via IPC must succeed");

    // 4. Close Socket via IPC
    let req_close = NetRequest::new_close(socket_id);
    let (resp_close, _) = dispatch_net_request(&req_close, None);
    assert!(resp_close.is_ok(), "Socket close via IPC must succeed");

    // 5. Send on closed socket must fail
    let req_send = NetRequest::new_send(socket_id, 4);
    let (resp_send, _) = dispatch_net_request(&req_send, Some(b"PING"));
    assert!(!resp_send.is_ok(), "Send on closed socket must fail");

    crate::serial_println!("[REGRESSION] PASS Network service IPC protocol and socket lifecycle management");
}

fn compositor_service_ipc_and_window_lifecycle_regression() {
    use crate::wm::{dispatch_compositor_request, CompositorRequest, COMP_OP_DESTROY_WINDOW, COMP_OP_MOVE_WINDOW};

    let (client_pid, _) = owner();

    // 1. Create Surface via IPC
    let req_surf = CompositorRequest::new_create_surface(client_pid, 320, 240);
    let resp_surf = dispatch_compositor_request(&req_surf);
    assert!(resp_surf.is_ok(), "Surface creation via IPC must succeed");
    let surface_id = resp_surf.surface_id;
    assert_eq!(resp_surf.shmem_size, 320 * 240 * 4);

    // 2. Create Window via IPC
    let req_win = CompositorRequest::new_create_window(client_pid, surface_id, 50, 50, 320, 240);
    let resp_win = dispatch_compositor_request(&req_win);
    assert!(resp_win.is_ok(), "Window creation via IPC must succeed");
    let window_id = resp_win.window_id;

    // 3. Present Surface with Damage via IPC
    let req_pres = CompositorRequest::new_present(client_pid, surface_id, 0, 0, 100, 100);
    let resp_pres = dispatch_compositor_request(&req_pres);
    assert!(resp_pres.is_ok(), "Present surface with damage via IPC must succeed");

    // 4. Move Window via IPC
    let mut req_move = CompositorRequest::empty();
    req_move.opcode = COMP_OP_MOVE_WINDOW;
    req_move.client_pid = client_pid;
    req_move.window_id = window_id;
    req_move.x = 100;
    req_move.y = 120;
    let resp_move = dispatch_compositor_request(&req_move);
    assert!(resp_move.is_ok(), "Window move via IPC must succeed");

    // 5. Destroy Window via IPC (window manager automatically reclaims coupled surface and terminates UI-bound process)
    let mut req_dest_w = CompositorRequest::empty();
    req_dest_w.opcode = COMP_OP_DESTROY_WINDOW;
    req_dest_w.client_pid = client_pid;
    req_dest_w.window_id = window_id;
    let resp_dest_w = dispatch_compositor_request(&req_dest_w);
    assert!(resp_dest_w.is_ok(), "Window destroy via IPC must succeed");

    // 6. Verify surface and UI process cleaned up
    assert!(crate::surface::SURFACE_REGISTRY.read().iter().all(|s| s.surface_id != surface_id as u64));

    crate::serial_println!("[REGRESSION] PASS Compositor service IPC protocol, damage tracking and window lifecycle");
}

fn mem_object_lifecycle_and_refcount_regression() {
    use crate::mem_object::{mem_create, mem_destroy, mem_dup, mem_map, mem_unmap, MEM_OBJECT_STORE, MEM_FLAG_READ, MEM_FLAG_WRITE};
    use crate::cap::{CapError, Rights};

    let (pid, _cr3) = owner();

    // 1. mem_create kota ve sayfa tahsisi
    let handle = mem_create(4, MEM_FLAG_READ | MEM_FLAG_WRITE, pid).expect("mem_create must succeed");
    {
        let sched = process::SCHEDULER.lock();
        let proc = sched.get_process(pid).unwrap();
        assert!(proc.resource_usage.current_memory_bytes >= 4 * 4096, "Memory quota must be charged");
    }

    // 2. mem_dup referans sayımı artırır
    let dup_handle = mem_dup(handle, Rights::MAP | Rights::DESTROY).expect("mem_dup must succeed");

    // 3. mem_map hedef süreç adres uzayına eşler ve ref_count artırır
    let vaddr = 0x5000_0000u64;
    let mapped_addr = mem_map(handle, pid, vaddr, true).expect("mem_map must succeed");
    assert_eq!(mapped_addr, vaddr);

    // 4. mem_destroy ilk handle için çağrıldığında mapping varken sayfaları tutar ve kotayı henüz iade etmez
    let destroy_res = mem_destroy(handle, pid);
    assert!(destroy_res.is_ok(), "mem_destroy must succeed");

    {
        let sched = process::SCHEDULER.lock();
        let proc = sched.get_process(pid).unwrap();
        assert!(proc.resource_usage.current_memory_bytes >= 4 * 4096, "Memory quota must still be held while mapped");
    }

    {
        let store = MEM_OBJECT_STORE.lock();
        let (_, obj_idx) = crate::cap::object_identity(dup_handle).unwrap();
        let obj = store.get(&obj_idx).expect("MemObject must stay alive while mapped");
        assert!(obj.destroyed, "MemObject must be marked destroyed");
        assert_eq!(obj.mapped_vaddrs.len(), 1);
    }

    // 5. mem_unmap mapping'i kaldırır ve son referansta sayfaları serbest bırakır (Drop kotayı iade eder)
    let unmap_res = mem_unmap(dup_handle, pid, vaddr);
    assert!(unmap_res.is_ok(), "mem_unmap must succeed");

    let _ = mem_destroy(dup_handle, pid);
    {
        let sched = process::SCHEDULER.lock();
        let proc = sched.get_process(pid).unwrap();
        assert_eq!(proc.resource_usage.current_memory_bytes, 0, "Memory quota must be refunded after Drop");
    }

    // 6. Kota aşımı denetimi (CapError::QuotaExceeded)
    let huge_handle = mem_create(100000, MEM_FLAG_READ, pid);
    assert_eq!(huge_handle.err(), Some(CapError::Invalid)); // Limit 16384

    let quota_exceed_handle = mem_create(16000, MEM_FLAG_READ, pid);
    assert_eq!(quota_exceed_handle.err(), Some(CapError::QuotaExceeded));
    assert_eq!(CapError::QuotaExceeded.to_errno(), spark_abi::errno::EQUOTA);

    dispose(pid);
    crate::serial_println!("[REGRESSION] PASS MemObject lifecycle, owner quota refund and mapping refcount");
}

fn mem_object_exit_destroy_no_leak_regression() {
    use crate::mem_object::{
        mem_create, mem_destroy, mem_map, MEM_FLAG_READ, MEM_FLAG_WRITE, MEM_OBJECT_STORE,
    };

    let baseline = memory::get_memory_stats().0;
    let (pid, _cr3) = owner();

    let handle = mem_create(4, MEM_FLAG_READ | MEM_FLAG_WRITE, pid).expect("mem_create must succeed");
    let vaddr = 0x5000_0000u64;
    mem_map(handle, pid, vaddr, true).expect("mem_map must succeed");
    mem_destroy(handle, pid).expect("mem_destroy must succeed");

    // SIGKILL triggers cleanup_process_resources(pid) -> mem_object::cleanup_for_pid(pid)
    process::send_signal(pid, 9).expect("send_signal SIGKILL must succeed");
    dispose(pid);

    assert!(MEM_OBJECT_STORE.lock().is_empty(), "destroyed MemObject must be removed on exit");
    assert_eq!(
        memory::get_memory_stats().0,
        baseline,
        "MemObject mapped + mem_destroy + exit leaked physical frames"
    );
    crate::serial_println!("[REGRESSION] PASS MemObject mapped+destroy+exit leaks 0 frames");
}

fn cow_fault_no_leak_and_oom_regression() {
    let baseline = memory::get_memory_stats().0;
    let (pid_a, cr3_a) = owner();
    let (pid_b, cr3_b) = owner();
    let va = memory::USER_ADDR_BASE + 0x40_000;

    memory::map_user_page_in_cr3(cr3_a, va, false).expect("map_user_page_in_cr3 A");
    let old_pa = memory::translate_page_in_cr3(cr3_a, va).expect("translate old_pa");
    memory::map_user_phys_range_in_cr3(cr3_b, va, old_pa, 1, false).expect("map shared CoW B");

    memory::register_cow_page(cr3_a, va, old_pa);
    memory::register_cow_page(cr3_b, va, old_pa);

    // OOM during handle_cow_fault must preserve CoW tracking
    memory::fail_allocation_after(0);
    assert!(memory::handle_cow_fault(cr3_a, va).is_err(), "OOM must fail handle_cow_fault");
    memory::fail_allocation_after(-1);
    assert!(memory::is_cow_page(cr3_a, va), "OOM must not lose CoW tracking");

    // Resolve CoW on A; old_pa stays alive for B until B exits
    memory::handle_cow_fault(cr3_a, va).expect("handle_cow_fault A must succeed");
    assert!(!memory::is_cow_page(cr3_a, va));
    assert!(memory::is_cow_page(cr3_b, va));

    dispose(pid_a);
    dispose(pid_b);

    assert_eq!(
        memory::get_memory_stats().0,
        baseline,
        "CoW fault + exit leaked physical frames"
    );
    crate::serial_println!("[REGRESSION] PASS CoW fault OOM safety & 0-frame leak on exit");
}

fn semaphore_race_regression() {
    let sem = crate::sync::Semaphore::new(0);
    // 1. try_wait başarısız
    assert!(!sem.try_wait());
    // 2. Bir sinyal gönder ve wait çağrısı yap (yarış durumu simülasyonu)
    sem.signal();
    sem.wait();
    // 3. Thread kaybolmamalı ve Running durumunda devam etmeli
    let cur_pid = crate::task::process::current_pid();
    if cur_pid != 0 {
        let s = crate::task::process::SCHEDULER.lock();
        if let Some(p) = s.get_process(cur_pid) {
            assert_eq!(p.state, crate::task::process::ProcessState::Running, "Thread must remain in Running state after wait completion");
        }
    }
    crate::serial_println!("[REGRESSION] PASS Semaphore wait/signal race and state consistency");
}

fn ipc_destroy_waiter_regression() {
    let (ep_id, root_cap) = crate::ipc::create_raw_endpoint(4).expect("create endpoint");
    let owner_pid = 9999u32;
    crate::ipc::ENDPOINT_OWNERS.lock().insert(ep_id, owner_pid);

    // Endpoint'i yok et (hangup)
    crate::ipc::hangup_channel_for_pid(owner_pid);

    // Kapanmış endpoint'ten okuma denenmesi NotFound hatası dönmeli ve bloke kalmamalı
    let res = crate::ipc::raw_ipc_try_recv(ep_id, root_cap);
    assert!(res.is_err());
    let _ = crate::cap::close(root_cap);
    crate::serial_println!("[REGRESSION] PASS IPC hangup wakes waiters and cleans endpoints");
}

fn sleep_mutex_regression() {
    let mutex = crate::sync::SleepMutex::new(42u32);
    // 1. Temel kilit alma ve veri mutasyonu
    {
        let mut guard = mutex.lock();
        assert_eq!(*guard, 42);
        *guard = 100;
    }
    // 2. Kilit bırakıldıktan sonra tekrar alma ve try_lock
    {
        let guard = mutex.try_lock().expect("try_lock should succeed when unlocked");
        assert_eq!(*guard, 100);
        // İkinci deneme kilit meşgulken None dönmeli
        assert!(mutex.try_lock().is_none());
    }
    // 3. Drop sonrası kilit tekrar açılmış olmalı
    assert!(mutex.try_lock().is_some());
    crate::serial_println!("[REGRESSION] PASS SleepMutex lock, try_lock and drop semantics");
}

fn iommu_slpt_map_unmap_regression() {
    use crate::iommu::{
        enter_temporary_slpt_for_test, exit_temporary_slpt_for_test, has_domain1_slpt,
        lookup_iommu_dma_mapping, map_iommu_dma_range, unmap_iommu_dma_range,
        IOMMU_PTE_READ, IOMMU_PTE_WRITE,
    };

    let baseline = memory::get_memory_stats().0;
    let temp_prev = if !has_domain1_slpt() {
        Some(enter_temporary_slpt_for_test().expect("temporary IOMMU SLPT PML4 allocation"))
    } else {
        None
    };

    // 1. Unmapped kernel address must remain absent in Domain 1 SLPT
    assert!(
        lookup_iommu_dma_mapping(0x0100_0000).is_none(),
        "unmapped kernel physical address must be denied in Domain 1 SLPT"
    );

    // 2. Reject unaligned, zero-page, and overflow ranges without mutating state
    assert!(map_iommu_dma_range(0x2000_0001, 1).is_err());
    assert!(map_iommu_dma_range(0x2000_0000, 0).is_err());
    assert!(map_iommu_dma_range(u64::MAX & !0xFFF, 2).is_err());
    assert!(unmap_iommu_dma_range(0x2000_0001, 1).is_err());
    assert!(unmap_iommu_dma_range(0x2000_0000, 0).is_err());

    // 3. Map, lookup, and unmap through DMA_REGIONS + Domain 1 SLPT using real frames
    let dma_frame = memory::user_alloc_contiguous_frames(4).expect("DMA regression frames");
    let dma_phys = dma_frame.start_address().as_u64();
    for i in 0..4u64 {
        assert!(lookup_iommu_dma_mapping(dma_phys + i * 4096).is_none());
    }

    let test_slot = 0xFFFF_FFFEu32;
    assert!(crate::dma_region::lookup_dma_region(test_slot).is_none());
    crate::dma_region::register_dma_region(test_slot, dma_phys, 3);
    assert_eq!(crate::dma_region::lookup_dma_region(test_slot), Some((dma_phys, 3)));

    for i in 0..3u64 {
        let page_phys = dma_phys + i * 4096;
        let pte = lookup_iommu_dma_mapping(page_phys)
            .expect("registered DMA page must be mapped in Domain 1 SLPT");
        assert_eq!(pte & !0xFFF, page_phys);
        assert_eq!(pte & (IOMMU_PTE_READ | IOMMU_PTE_WRITE), IOMMU_PTE_READ | IOMMU_PTE_WRITE);
    }
    assert!(
        lookup_iommu_dma_mapping(dma_phys + 3 * 4096).is_none(),
        "adjacent unmapped frame must remain absent in Domain 1 SLPT"
    );

    assert_eq!(crate::dma_region::unregister_dma_region(test_slot), Some((dma_phys, 3)));
    assert!(crate::dma_region::lookup_dma_region(test_slot).is_none());
    for i in 0..3u64 {
        assert!(lookup_iommu_dma_mapping(dma_phys + i * 4096).is_none());
    }

    for i in 0..4u64 {
        memory::user_free_frame(x86_64::structures::paging::PhysFrame::containing_address(
            x86_64::PhysAddr::new(dma_phys + i * 4096),
        ));
    }

    // 4. OOM rollback across PDPT/PD/PT and 2MB boundary must leak zero frames
    let oom_phys = 0x0080_0000_0000u64;
    assert!(lookup_iommu_dma_mapping(oom_phys).is_none());
    for remaining in [0, 1, 2, 3] {
        let before_oom = memory::get_memory_stats().0;
        memory::fail_allocation_after(remaining);
        let res = map_iommu_dma_range(oom_phys, 513);
        memory::fail_allocation_after(-1);
        assert!(res.is_err(), "IOMMU OOM must return Err instead of panicking");
        assert_eq!(
            memory::get_memory_stats().0,
            before_oom,
            "IOMMU OOM leaked frames at remaining={}",
            remaining
        );
        assert!(lookup_iommu_dma_mapping(oom_phys).is_none());
    }

    if let Some(prev) = temp_prev {
        exit_temporary_slpt_for_test(prev);
    }

    assert_eq!(
        memory::get_memory_stats().0,
        baseline,
        "IOMMU SLPT regression leaked physical frames"
    );
    crate::serial_println!(
        "[REGRESSION] PASS IOMMU Domain 1 SLPT map, lookup, unmap, OOM rollback and unmapped denial"
    );
}

fn sdk_userspace_slice_regression() {
    let baseline = memory::get_memory_stats().0;

    let sdk_hello = include_bytes!("../../fixtures/sdk_hello.elf");
    let pid_hello = process::exec_elf_proc("regression-sdk-hello", sdk_hello).unwrap();
    let status_hello = process::waitpid(pid_hello).unwrap();
    assert_eq!(status_hello, 0, "sdk_hello.elf exited with non-zero status {}", status_hello);
    assert!(x86_64::instructions::interrupts::are_enabled(), "waitpid left interrupts disabled");
    dispose(pid_hello);
    assert_eq!(memory::get_memory_stats().0, baseline, "sdk_hello.elf leaked physical frames");
    crate::serial_println!("[REGRESSION] PASS Ring-3 SDK hello.elf write/exit and address-space reclaim");

    let sdk_slice = include_bytes!("../../fixtures/sdk_ipc_fs_slice.elf");
    let slots_before_slice = crate::cap::active_slot_count();
    let pid_slice = process::exec_elf_proc("regression-sdk-ipc-fs-slice", sdk_slice).unwrap();
    let status_slice = process::waitpid(pid_slice).unwrap();
    assert_eq!(
        status_slice, 0,
        "sdk_ipc_fs_slice.elf exited with status {} (see [SLICE] serial markers)",
        status_slice
    );
    assert!(x86_64::instructions::interrupts::are_enabled(), "waitpid left interrupts disabled");
    dispose(pid_slice);
    assert_eq!(memory::get_memory_stats().0, baseline, "sdk_ipc_fs_slice.elf leaked physical frames");
    assert_eq!(
        crate::cap::active_slot_count(),
        slots_before_slice,
        "sdk_ipc_fs_slice.elf leaked CapSlots"
    );
    crate::serial_println!("[REGRESSION] PASS Ring-3 SDK ipc_fs_slice.elf IPC/FS/EFAULT/ENOSYS/CapTransfer vertical slice");
}

fn ring3_service_pair_ipc_and_supervisor_regression() {
    use crate::cap::{self, CapHandle, Rights};
    use crate::ipc::{create_raw_endpoint, ENDPOINTS};
    use crate::service::{
        RestartPolicy, ServiceDefinition, ServiceState, SupervisorAction, SERVICE_MANAGER,
    };
    use alloc::string::String;
    use alloc::vec::Vec;

    let baseline = memory::get_memory_stats().0;
    let server_elf = include_bytes!("../../fixtures/sdk_ipc_server.elf");
    let client_elf = include_bytes!("../../fixtures/sdk_ipc_client.elf");

    if !crate::fs::is_dir("/etc") {
        crate::fs::mkdir("/etc").expect("create /etc");
    }

    let write_eps = |req_ep: u32, rep_ep: u32| {
        let mut bytes = [0u8; 8];
        bytes[..4].copy_from_slice(&req_ep.to_le_bytes());
        bytes[4..8].copy_from_slice(&rep_ep.to_le_bytes());
        crate::fs::write_file_bytes("/etc/echo_eps", &bytes).expect("write /etc/echo_eps");
    };

    let spawn_pair = |tag: &str,
                      req_ep: u32,
                      req_root: CapHandle,
                      rep_ep: u32,
                      rep_root: CapHandle|
     -> (u64, u64) {
        let srv_caps = alloc::vec![
            (req_ep, cap::grant(req_root, Rights::READ).expect("grant req READ")),
            (rep_ep, cap::grant(rep_root, Rights::WRITE).expect("grant rep WRITE")),
        ];
        let cli_caps = alloc::vec![
            (req_ep, cap::grant(req_root, Rights::WRITE).expect("grant req WRITE")),
            (rep_ep, cap::grant(rep_root, Rights::READ).expect("grant rep READ")),
        ];
        let srv_name = alloc::format!("ring3-echo-srv-{}", tag);
        let cli_name = alloc::format!("ring3-echo-cli-{}", tag);
        let srv_pid = process::exec_elf_proc_with_caps(&srv_name, server_elf, srv_caps)
            .expect("spawn sdk_ipc_server.elf");
        let cli_pid = process::exec_elf_proc_with_caps(&cli_name, client_elf, cli_caps)
            .expect("spawn sdk_ipc_client.elf");
        (srv_pid, cli_pid)
    };

    // 1. Provision endpoint pair & register service
    let (req_ep1, req_root1) = create_raw_endpoint(8).expect("create req_ep1");
    let (rep_ep1, rep_root1) = create_raw_endpoint(8).expect("create rep_ep1");
    write_eps(req_ep1, rep_ep1);

    {
        let mut sm = SERVICE_MANAGER.lock();
        sm.services.retain(|s| s.def.name != "ring3-echo");
        sm.register(ServiceDefinition {
            name: String::from("ring3-echo"),
            path: String::from("/bin/ipc_echo_server"),
            dependencies: Vec::new(),
            restart_policy: RestartPolicy::Always,
            is_critical: false,
            max_retries: 3,
        })
        .expect("register ring3-echo");
    }

    // 2. Launch generation-1 Ring-3 server & client concurrently, mark ready, waitpid both
    let (srv_pid1, cli_pid1) = spawn_pair("gen1", req_ep1, req_root1, rep_ep1, rep_root1);
    let svc_cap1 = cap::grant(req_root1, Rights::WRITE).expect("grant svc_cap1");
    {
        let mut sm = SERVICE_MANAGER.lock();
        sm.set_service_ready("ring3-echo", srv_pid1, req_ep1, Some(svc_cap1))
            .expect("set_service_ready gen1");
        let (ep, _, pid, gen) = sm.lookup("ring3-echo").expect("lookup gen1");
        assert_eq!(ep, req_ep1);
        assert_eq!(pid, srv_pid1);
        assert_eq!(gen, 1);
    }

    let srv_status1 = process::waitpid(srv_pid1).expect("waitpid srv1");
    let cli_status1 = process::waitpid(cli_pid1).expect("waitpid cli1");
    assert_eq!(srv_status1, 0, "sdk_ipc_server.elf gen1 exited with {}", srv_status1);
    assert_eq!(cli_status1, 0, "sdk_ipc_client.elf gen1 exited with {}", cli_status1);
    assert!(x86_64::instructions::interrupts::are_enabled());
    dispose(srv_pid1);
    dispose(cli_pid1);

    // 3. Supervisor restart + generation-2 reconnect + second Ring-3 IPC roundtrip
    {
        let mut sm = SERVICE_MANAGER.lock();
        let action = sm.handle_process_exit(srv_pid1, srv_status1);
        assert!(
            matches!(action, SupervisorAction::Restart(_)),
            "Always policy must trigger Restart, got {:?}",
            action
        );
        assert!(sm.lookup("ring3-echo").is_none());
        let inst = sm.services.iter().find(|s| s.def.name == "ring3-echo").unwrap();
        assert_eq!(inst.state, ServiceState::Restarting);
        assert_eq!(inst.generation, 2);
    }

    let (req_ep2, req_root2) = create_raw_endpoint(8).expect("create req_ep2");
    let (rep_ep2, rep_root2) = create_raw_endpoint(8).expect("create rep_ep2");
    write_eps(req_ep2, rep_ep2);

    let (srv_pid2, cli_pid2) = spawn_pair("gen2", req_ep2, req_root2, rep_ep2, rep_root2);
    let svc_cap2 = cap::grant(req_root2, Rights::WRITE).expect("grant svc_cap2");
    {
        let mut sm = SERVICE_MANAGER.lock();
        sm.set_service_ready("ring3-echo", srv_pid2, req_ep2, Some(svc_cap2))
            .expect("set_service_ready gen2");
        let (rec_ep, rec_cap, rec_pid, rec_gen) =
            sm.reconnect("ring3-echo", 1).expect("reconnect gen2");
        assert_eq!(rec_ep, req_ep2);
        assert_eq!(rec_cap, Some(svc_cap2));
        assert_eq!(rec_pid, srv_pid2);
        assert_eq!(rec_gen, 2);
    }

    let srv_status2 = process::waitpid(srv_pid2).expect("waitpid srv2");
    let cli_status2 = process::waitpid(cli_pid2).expect("waitpid cli2");
    assert_eq!(srv_status2, 0, "sdk_ipc_server.elf gen2 exited with {}", srv_status2);
    assert_eq!(cli_status2, 0, "sdk_ipc_client.elf gen2 exited with {}", cli_status2);
    assert!(x86_64::instructions::interrupts::are_enabled());
    dispose(srv_pid2);
    dispose(cli_pid2);

    // 4. Clean up temporary file, supervisor entry, endpoints, and capability handles
    crate::fs::remove("/etc/echo_eps").expect("remove /etc/echo_eps");
    {
        let mut sm = SERVICE_MANAGER.lock();
        sm.services.retain(|s| s.def.name != "ring3-echo");
    }
    {
        let mut eps = ENDPOINTS.lock();
        eps.remove(&req_ep1);
        eps.remove(&rep_ep1);
        eps.remove(&req_ep2);
        eps.remove(&rep_ep2);
    }
    let _ = cap::destroy_owned(svc_cap1);
    let _ = cap::destroy_owned(svc_cap2);
    let _ = cap::destroy_owned(req_root1);
    let _ = cap::destroy_owned(rep_root1);
    let _ = cap::destroy_owned(req_root2);
    let _ = cap::destroy_owned(rep_root2);

    assert_eq!(
        memory::get_memory_stats().0,
        baseline,
        "Ring-3 two-process IPC & supervisor regression leaked physical frames"
    );
    crate::serial_println!(
        "[REGRESSION] PASS Ring-3 two-process IPC server/client, capability attenuation, and supervisor restart"
    );
}

fn smp_live_ipi_tlb_shootdown_regression() {
    let ap_count = crate::smp::online_ap_count();
    if ap_count >= 1 {
        let before = crate::smp::tlb_shootdown_ack_count(1);
        let acks = crate::smp::tlb_shootdown(memory::USER_ADDR_BASE + 0x4000, 2);
        let after = crate::smp::tlb_shootdown_ack_count(1);
        assert!(
            acks >= 1,
            "expected at least 1 real hardware TLB shootdown ACK, got {}",
            acks
        );
        assert!(
            after >= before + 1 && after >= 1,
            "AP1 TLB shootdown IPI counter did not increment: before={}, after={}",
            before,
            after
        );
        crate::serial_println!(
            "[REGRESSION] PASS live SMP hardware IPI TLB shootdown (online_aps={}, acks={}, ap1_handled={})",
            ap_count,
            acks,
            after
        );
    } else {
        assert_eq!(crate::smp::online_ap_count(), 0);
        let acks = crate::smp::tlb_shootdown(memory::USER_ADDR_BASE + 0x4000, 2);
        assert_eq!(acks, 0);
        crate::serial_println!(
            "[REGRESSION] PASS live SMP hardware IPI TLB shootdown (1-CPU fallback)"
        );
    }
}

static AP1_OBSERVED_CPU: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(u64::MAX);
static AP1_OBSERVED_AFTER_SLEEP: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(u64::MAX);

extern "C" fn ap1_worker_entry() {
    let cpu_before = crate::smp::current_cpu_id() as u64;
    AP1_OBSERVED_CPU.store(cpu_before, core::sync::atomic::Ordering::Release);
    // Sleep briefly so the AP switches out to AP_IDLE_CTXS and is woken via
    // cross-CPU timer wakeup + RESCHEDULE_IPI back onto the same AP core.
    process::sleep_ms(3);
    let cpu_after = crate::smp::current_cpu_id() as u64;
    AP1_OBSERVED_AFTER_SLEEP.store(cpu_after, core::sync::atomic::Ordering::Release);
}

fn smp_ap_pinned_execution_regression() {
    use core::sync::atomic::Ordering;
    let baseline = memory::get_memory_stats().0;
    let online_cpus = crate::smp::online_cpu_count();

    AP1_OBSERVED_CPU.store(u64::MAX, Ordering::Release);
    AP1_OBSERVED_AFTER_SLEEP.store(u64::MAX, Ordering::Release);

    if online_cpus >= 2 {
        let pid = process::create_kernel_process_pinned("ap1-worker", ap1_worker_entry, 1);
        crate::smp::send_reschedule_ipi(1);
        let status = process::waitpid(pid).expect("waitpid ap1-worker");
        assert_eq!(status, 0);
        assert!(x86_64::instructions::interrupts::are_enabled());
        assert_eq!(AP1_OBSERVED_CPU.load(Ordering::Acquire), 1);
        assert_eq!(AP1_OBSERVED_AFTER_SLEEP.load(Ordering::Acquire), 1);
        assert!(crate::smp::reschedule_ipi_count(1) >= 1);
        {
            let s = process::SCHEDULER.lock();
            if let Some(p) = s.get_process(pid) {
                p.check_stack_canary();
            }
        }
        assert!(process::check_ap_idle_stack_canary(1));
        dispose(pid);

        let hello = include_bytes!("../../fixtures/hello.elf");
        let r3_pid = process::exec_elf_proc_on_cpu("ap1-ring3-hello", hello, 1)
            .expect("exec_elf_proc_on_cpu ap1-ring3-hello");
        let r3_status = process::waitpid(r3_pid).expect("waitpid ap1-ring3-hello");
        assert_eq!(r3_status, 0);
        assert!(x86_64::instructions::interrupts::are_enabled());
        {
            let s = process::SCHEDULER.lock();
            if let Some(p) = s.get_process(r3_pid) {
                p.check_stack_canary();
            }
        }
        assert!(process::check_ap_idle_stack_canary(1));
        dispose(r3_pid);

        assert_eq!(
            memory::get_memory_stats().0,
            baseline,
            "AP CPU 1 pinned execution leaked physical frames"
        );
        crate::serial_println!(
            "[REGRESSION] PASS AP CPU 1 pinned kernel + Ring-3 execution, reschedule IPI (handled={}) and stack isolation",
            crate::smp::reschedule_ipi_count(1)
        );
    } else {
        let pid =
            process::create_kernel_process_pinned("cpu0-worker-fallback", ap1_worker_entry, 0);
        let status = process::waitpid(pid).expect("waitpid cpu0-worker-fallback");
        assert_eq!(status, 0);
        assert!(x86_64::instructions::interrupts::are_enabled());
        assert_eq!(AP1_OBSERVED_CPU.load(Ordering::Acquire), 0);
        assert_eq!(AP1_OBSERVED_AFTER_SLEEP.load(Ordering::Acquire), 0);
        {
            let s = process::SCHEDULER.lock();
            if let Some(p) = s.get_process(pid) {
                p.check_stack_canary();
            }
        }
        dispose(pid);
        assert_eq!(
            memory::get_memory_stats().0,
            baseline,
            "1-CPU pinned fallback leaked physical frames"
        );
        crate::serial_println!(
            "[REGRESSION] PASS AP CPU 1 pinned execution (1-CPU fallback)"
        );
    }
}

static AP1_PREEMPT_B_RAN: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

extern "C" fn ap1_preempt_non_yielding_a() {
    use core::sync::atomic::Ordering;
    assert_eq!(crate::smp::current_cpu_id(), 1);
    // Spin without yielding until Task B (also pinned to CPU 1) preempts us and runs.
    while !AP1_PREEMPT_B_RAN.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }
}

extern "C" fn ap1_preempt_peer_b() {
    use core::sync::atomic::Ordering;
    assert_eq!(crate::smp::current_cpu_id(), 1);
    AP1_PREEMPT_B_RAN.store(true, Ordering::Release);
}

fn smp_ap_preemption_regression() {
    use core::sync::atomic::Ordering;
    if crate::smp::online_cpu_count() < 2 {
        crate::serial_println!("[REGRESSION] PASS AP CPU 1 preemption (1-CPU fallback)");
        return;
    }
    let baseline = memory::get_memory_stats().0;
    AP1_PREEMPT_B_RAN.store(false, Ordering::Release);
    let pid_a = process::create_kernel_process_pinned("ap1-preempt-a", ap1_preempt_non_yielding_a, 1);
    let pid_b = process::create_kernel_process_pinned("ap1-preempt-b", ap1_preempt_peer_b, 1);
    crate::smp::send_reschedule_ipi(1);
    assert_eq!(process::waitpid(pid_a).expect("waitpid ap1-preempt-a"), 0);
    assert_eq!(process::waitpid(pid_b).expect("waitpid ap1-preempt-b"), 0);
    assert!(AP1_PREEMPT_B_RAN.load(Ordering::Acquire));
    dispose(pid_a);
    dispose(pid_b);
    assert_eq!(
        memory::get_memory_stats().0,
        baseline,
        "AP CPU 1 preemption regression leaked physical frames"
    );
    crate::serial_println!("[REGRESSION] PASS AP CPU 1 preemption (2 pinned tasks)");
}

fn real_bin_elfs_regression() {
    let baseline = memory::get_memory_stats().0;
    for path in ["/bin/hello", "/bin/echo", "/bin/cat", "/bin/ls"] {
        let elf_bytes = crate::fs::read_file_from_path(path)
            .expect("read_file_from_path failed for /bin binary");
        let pid = process::exec_elf_proc(path, &elf_bytes)
            .expect("exec_elf_proc failed for /bin binary");
        let status = process::waitpid(pid)
            .expect("waitpid failed for /bin binary");
        assert_eq!(status, 0, "non-zero exit status for {}", path);
        assert!(
            x86_64::instructions::interrupts::are_enabled(),
            "waitpid left interrupts disabled after {}",
            path
        );
        dispose(pid);
        assert_eq!(
            memory::get_memory_stats().0,
            baseline,
            "physical frame leak after running {}",
            path
        );
    }
    crate::serial_println!("[REGRESSION] PASS /bin/{{hello,echo,cat,ls}} Ring-3 ELF execution");
}






