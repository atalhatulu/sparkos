//! Phase 3 kernel hardening regression suite (QEMU `kernel-regression` feature).

use crate::{memory, serial_println};
use crate::task::process;

fn dispose_headless(pid: u64) {
    #[cfg(feature = "legacy-desktop")]
    crate::surface::cleanup_surfaces_for_pid(pid);
    process::release_process_address_space(pid);
    let mut sched = process::SCHEDULER.lock();
    if let Some(proc) = sched.get_process_mut(pid) {
        crate::cap::destroy_process_cspace(&mut proc.cap_table);
    }
    sched.purge_pid(pid);
    crate::task::PROCESS_LIST.lock().remove(&pid);
}

fn test_caller_identity_and_dispatchers() {
    use crate::wm::{
        dispatch_compositor_request_for_caller, CompositorRequest,
        COMP_OP_CREATE_SURFACE, COMP_OP_CREATE_WINDOW, COMP_OP_DESTROY_WINDOW,
        COMP_OP_FOCUS_WINDOW, COMP_OP_MOVE_WINDOW,
    };
    use crate::service::{ServiceManager, ServiceRequest, SVC_OP_READY, SVC_OP_REGISTER};
    use crate::input::{
        dispatch_input_request_for_caller, InputRequest, INPUT_OP_POLL_EVENT, INPUT_OP_SEND_EVENT,
    };
    use crate::fs::{dispatch_fs_request, FsRequest, FS_OP_READ};
    use crate::net_socket::{dispatch_net_request, NetRequest, NET_OP_CLOSE, NET_OP_SOCKET};

    // 1. Compositor dispatcher: caller_pid != req.client_pid -> EPERM
    let mut req_spoof = CompositorRequest::new_create_surface(42, 64, 64);
    let resp_spoof = dispatch_compositor_request_for_caller(99, &req_spoof);
    assert_eq!(resp_spoof.status, spark_abi::errno::EPERM as u32);

    // 2. Compositor: FOCUS_WINDOW / MOVE_WINDOW / DESTROY_WINDOW error & owner checks
    let cr3 = memory::clone_active_cr3().expect("harden compositor CR3");
    process::set_preemption_enabled(false);
    let owner_pid = process::create_user_process(
        "harden-comp",
        memory::USER_ADDR_BASE,
        memory::USER_STACK_TOP,
        cr3,
        crate::gdt::GDT.1.user_code_selector.0,
        crate::gdt::GDT.1.user_data_selector.0,
    );
    process::remove_process_from_ready(owner_pid);
    process::set_preemption_enabled(true);
    let other_pid = owner_pid + 1;
    req_spoof = CompositorRequest::new_create_surface(owner_pid, 64, 64);
    let resp_s = dispatch_compositor_request_for_caller(owner_pid, &req_spoof);
    assert!(resp_s.is_ok());

    let req_w = CompositorRequest::new_create_window(owner_pid, resp_s.surface_id, 10, 10, 64, 64);
    let resp_w = dispatch_compositor_request_for_caller(owner_pid, &req_w);
    assert!(resp_w.is_ok());
    let wid = resp_w.window_id;

    // Non-owner cannot focus, move, or destroy window
    let mut req_focus = CompositorRequest::empty();
    req_focus.opcode = COMP_OP_FOCUS_WINDOW;
    req_focus.client_pid = other_pid;
    req_focus.window_id = wid;
    assert_eq!(
        dispatch_compositor_request_for_caller(other_pid, &req_focus).status,
        spark_abi::errno::EPERM as u32
    );

    // Focus nonexistent window -> ENOENT
    req_focus.client_pid = owner_pid;
    req_focus.window_id = 0xDEAD_BEEF;
    assert_eq!(
        dispatch_compositor_request_for_caller(owner_pid, &req_focus).status,
        spark_abi::errno::ENOENT as u32
    );

    // Owner focus succeeds
    req_focus.window_id = wid;
    assert!(dispatch_compositor_request_for_caller(owner_pid, &req_focus).is_ok());

    // Move by wrong owner -> EPERM (not silently swallowed)
    let mut req_move = CompositorRequest::empty();
    req_move.opcode = COMP_OP_MOVE_WINDOW;
    req_move.client_pid = other_pid;
    req_move.window_id = wid;
    assert_eq!(
        dispatch_compositor_request_for_caller(other_pid, &req_move).status,
        spark_abi::errno::EPERM as u32
    );

    // Destroy by wrong owner -> EPERM
    let mut req_dest = CompositorRequest::empty();
    req_dest.opcode = COMP_OP_DESTROY_WINDOW;
    req_dest.client_pid = other_pid;
    req_dest.window_id = wid;
    assert_eq!(
        dispatch_compositor_request_for_caller(other_pid, &req_dest).status,
        spark_abi::errno::EPERM as u32
    );

    // Verify destroy_window cleans up per-process FDs for the terminated owner
    let wm_fd = crate::fd::open_for_pid(owner_pid, "/etc/hostname", crate::fd::O_RDONLY)
        .expect("open fd for wm owner_pid");
    assert!(wm_fd >= 3);
    assert!(crate::fd::has_process_fd_table(owner_pid));

    // Cleanup by real owner
    req_dest.client_pid = owner_pid;
    assert!(dispatch_compositor_request_for_caller(owner_pid, &req_dest).is_ok());
    assert!(
        !crate::fd::has_process_fd_table(owner_pid),
        "destroy_window must clean up terminated process FDs"
    );

    // Ensure non-existent destroy returns ENOENT
    assert_eq!(
        dispatch_compositor_request_for_caller(owner_pid, &req_dest).status,
        spark_abi::errno::ENOENT as u32
    );
    dispose_headless(owner_pid);

    // 3. ServiceManager dispatcher: caller_pid != req.client_pid -> EPERM,
    //    live service overwrite -> EPERM, READY by non-owner -> EPERM
    let mut mgr = ServiceManager::new();
    let mut reg_req = ServiceRequest::empty();
    reg_req.opcode = SVC_OP_REGISTER;
    reg_req.client_pid = 100;
    reg_req.extra = 7;
    reg_req.set_name("harden_svc");

    // Spoofed caller
    let (r_spoof, _) = mgr.dispatch_request_for_caller(101, &reg_req, None);
    assert_eq!(r_spoof.status, spark_abi::errno::EPERM as u32);

    // Legitimate register
    let (r_ok, _) = mgr.dispatch_request_for_caller(100, &reg_req, None);
    assert!(r_ok.is_ok());

    // Another pid cannot hijack live service
    let mut hijack_req = ServiceRequest::empty();
    hijack_req.opcode = SVC_OP_REGISTER;
    hijack_req.client_pid = 200;
    hijack_req.extra = 9;
    hijack_req.set_name("harden_svc");
    let (r_hijack, _) = mgr.dispatch_request_for_caller(200, &hijack_req, None);
    assert_eq!(r_hijack.status, spark_abi::errno::EPERM as u32);

    // Non-owner cannot mark READY
    let mut ready_req = ServiceRequest::empty();
    ready_req.opcode = SVC_OP_READY;
    ready_req.client_pid = 200;
    ready_req.set_name("harden_svc");
    let (r_ready_bad, _) = mgr.dispatch_request_for_caller(200, &ready_req, None);
    assert_eq!(r_ready_bad.status, spark_abi::errno::EPERM as u32);

    // Owner READY succeeds
    ready_req.client_pid = 100;
    let (r_ready_ok, _) = mgr.dispatch_request_for_caller(100, &ready_req, None);
    assert!(r_ready_ok.is_ok());

    // 4. Input dispatcher caller-identity EPERM
    let mut in_req = InputRequest::empty();
    in_req.opcode = INPUT_OP_SEND_EVENT;
    in_req.client_pid = 100;
    assert_eq!(
        dispatch_input_request_for_caller(101, &in_req).status,
        spark_abi::errno::EPERM as u32
    );
    in_req.opcode = INPUT_OP_POLL_EVENT;
    assert_eq!(
        dispatch_input_request_for_caller(101, &in_req).status,
        spark_abi::errno::EPERM as u32
    );

    // 5. FS dispatcher overflow-safe read
    let mut fs_req = FsRequest::empty();
    fs_req.opcode = FS_OP_READ;
    fs_req.set_path("/etc/hostname");
    fs_req.offset = 1;
    fs_req.length = u64::MAX;
    let (fs_resp, _) = dispatch_fs_request(&fs_req, None);
    assert!(fs_resp.is_ok());

    // 6. Net dispatcher invalid proto and invalid close
    let mut net_bad_proto = NetRequest::empty();
    net_bad_proto.opcode = NET_OP_SOCKET;
    net_bad_proto.proto = 9999;
    assert_eq!(
        dispatch_net_request(&net_bad_proto, None).0.status,
        spark_abi::errno::EINVAL as u32
    );
    let mut net_bad_close = NetRequest::empty();
    net_bad_close.opcode = NET_OP_CLOSE;
    net_bad_close.socket_id = 0xBEEF;
    assert_eq!(
        dispatch_net_request(&net_bad_close, None).0.status,
        spark_abi::errno::EBADF as u32
    );

    let _ = COMP_OP_CREATE_SURFACE;
    let _ = COMP_OP_CREATE_WINDOW;
    serial_println!("[REGRESSION] PASS Harden caller-identity EPERM and IPC dispatcher validation");
}

fn test_sec_mem_page_end_cstr_and_negative_paths() {
    let baseline = memory::get_memory_stats().0;

    // Negative paths (kernel CR3 active)
    assert!(crate::sec_mem::read_user_cstr(0, 256).is_err());
    assert!(crate::sec_mem::read_user_cstr(0xFFFF_8000_0000_0000, 256).is_err());
    assert!(crate::sec_mem::read_user_cstr(memory::USER_ADDR_BASE, 0).is_err());

    let mut tmp = [0u8; 8];
    assert!(crate::sec_mem::copy_from_user(0, &mut tmp).is_err());
    assert!(crate::sec_mem::copy_from_user(0xFFFF_8000_0000_0000, &mut tmp).is_err());
    assert!(crate::sec_mem::copy_to_user(0, &tmp).is_err());
    assert!(crate::sec_mem::copy_to_user(0xFFFF_8000_0000_0000, &tmp).is_err());

    // Positive + boundary test with a real mapped user page in an isolated CR3
    let cr3 = memory::clone_active_cr3().expect("harden CR3");
    process::set_preemption_enabled(false);
    let pid = process::create_user_process(
        "harden-secmem",
        memory::USER_ADDR_BASE,
        memory::USER_STACK_TOP,
        cr3,
        crate::gdt::GDT.1.user_code_selector.0,
        crate::gdt::GDT.1.user_data_selector.0,
    );
    process::remove_process_from_ready(pid);
    process::set_preemption_enabled(true);

    let user_va = memory::USER_ADDR_BASE + 0x20_000;
    assert!(memory::map_user_page_in_cr3(cr3, user_va, true).is_ok());
    let pa = memory::translate_page_in_cr3(cr3, user_va).expect("mapped user page");

    // Put "ok\0" in the last 3 bytes of the page; next page (user_va + 4096) is unmapped.
    let phys_off = unsafe { crate::memory::PHYS_OFFSET };
    unsafe {
        let base = (phys_off + pa.as_u64()) as *mut u8;
        core::ptr::write_volatile(base.add(4093), b'o');
        core::ptr::write_volatile(base.add(4094), b'k');
        core::ptr::write_volatile(base.add(4095), 0);
    }

    let (prev_frame, prev_flags) = x86_64::registers::control::Cr3::read();
    unsafe {
        x86_64::registers::control::Cr3::write(
            x86_64::structures::paging::PhysFrame::containing_address(x86_64::PhysAddr::new(cr3)),
            x86_64::registers::control::Cr3Flags::empty(),
        );
    }

    let cstr_res = crate::sec_mem::read_user_cstr(user_va + 4093, 256);
    assert_eq!(cstr_res.as_deref(), Ok("ok"));

    // Unterminated string running into unmapped next page must return Err without faulting
    unsafe {
        let base = (phys_off + pa.as_u64()) as *mut u8;
        core::ptr::write_volatile(base.add(4095), b'!');
    }
    assert!(crate::sec_mem::read_user_cstr(user_va + 4093, 256).is_err());

    // copy_to_user + copy_from_user roundtrip on the mapped user page
    assert!(crate::sec_mem::copy_to_user(user_va, b"spark").is_ok());
    let mut readback = [0u8; 5];
    assert!(crate::sec_mem::copy_from_user(user_va, &mut readback).is_ok());
    assert_eq!(&readback, b"spark");

    unsafe {
        x86_64::registers::control::Cr3::write(prev_frame, prev_flags);
    }

    dispose_headless(pid);
    assert_eq!(memory::get_memory_stats().0, baseline, "sec_mem harden test leaked frames");
    serial_println!("[REGRESSION] PASS Harden sec_mem read_user_cstr page-end & copy_from/to_user");
}

fn test_fd_open_close_rights_and_stdio_reservation() {
    use crate::cap::{self, CapError, ObjectKind, Rights};
    use crate::fd::FdTable;
    use crate::syscall_cap::{
        check_fd_access_in_table, close_fd_in_table, grant_fd_in_table, seed_stdio,
    };

    // 1. Pure cap helpers: sys_open grants READ|WRITE|DESTROY so close succeeds
    let mut table = alloc::vec::Vec::new();
    seed_stdio(&mut table).unwrap();

    let obj = cap::create_object(ObjectKind::Fd).unwrap();
    let open_rights = Rights::READ | Rights::WRITE | Rights::DESTROY;
    grant_fd_in_table(&mut table, 3, obj, open_rights).unwrap();

    assert!(check_fd_access_in_table(&table, 3, Rights::READ).is_ok());
    assert!(check_fd_access_in_table(&table, 3, Rights::WRITE).is_ok());
    assert!(check_fd_access_in_table(&table, 3, Rights::DESTROY).is_ok());

    close_fd_in_table(&mut table, 3).unwrap();
    assert!(matches!(
        check_fd_access_in_table(&table, 3, Rights::READ),
        Err(CapError::NotFound)
    ));
    let _ = cap::close(obj);

    // 2. FdTable::open must never return 0..=2 (stdio reserved)
    let mut fd_table = FdTable::new();
    let fd1 = fd_table.open("/etc/hostname", crate::fd::O_RDONLY).expect("open hostname");
    let fd2 = fd_table.open("/etc/hostname", crate::fd::O_RDONLY).expect("open hostname 2");
    assert!(fd1 >= 3, "allocated fd {} collided with stdio 0..=2", fd1);
    assert!(fd2 >= 3 && fd2 != fd1);
    fd_table.close(fd1).unwrap();
    let fd3 = fd_table.open("/etc/hostname", crate::fd::O_RDONLY).expect("reopen");
    assert_eq!(fd3, fd1);
    fd_table.close(fd2).unwrap();
    fd_table.close(fd3).unwrap();

    serial_println!("[REGRESSION] PASS Harden sys_open->close DESTROY rights and fd >= 3 reservation");
}

fn test_cow_nx_and_map_user_phys_bounds() {
    use x86_64::structures::paging::{PageTableFlags, PhysFrame};
    use x86_64::PhysAddr;

    let baseline = memory::get_memory_stats().0;
    let cr3 = memory::clone_active_cr3().expect("harden CR3");
    process::set_preemption_enabled(false);
    let pid = process::create_user_process(
        "harden-cow-nx",
        memory::USER_ADDR_BASE,
        memory::USER_STACK_TOP,
        cr3,
        crate::gdt::GDT.1.user_code_selector.0,
        crate::gdt::GDT.1.user_data_selector.0,
    );
    process::remove_process_from_ready(pid);
    process::set_preemption_enabled(true);
    let user_va = memory::USER_ADDR_BASE + 0x30_000;

    // 1. CoW fault must remap writable page with NO_EXECUTE (never RWX)
    assert!(memory::map_user_page_in_cr3(cr3, user_va, false).is_ok());
    let old_pa = memory::translate_page_in_cr3(cr3, user_va).expect("mapped user page");
    memory::register_cow_page(cr3, user_va, old_pa);
    assert!(memory::handle_cow_fault(cr3, user_va).is_ok());
    let flags = memory::page_flags_in_cr3(cr3, user_va).expect("CoW remapped flags");
    assert!(flags.contains(PageTableFlags::WRITABLE), "CoW page must be WRITABLE");
    assert!(flags.contains(PageTableFlags::USER_ACCESSIBLE), "CoW page must be USER_ACCESSIBLE");
    assert!(flags.contains(PageTableFlags::NO_EXECUTE), "CoW page must have NO_EXECUTE (no RWX)");

    // 2. map_user_phys_range_in_cr3 rejects below USER_ADDR_BASE, overflow, and already-mapped VA
    assert!(memory::map_user_phys_range_in_cr3(cr3, 0x1000, PhysAddr::new(0x1000), 1, true).is_err());
    assert!(memory::map_user_phys_range_in_cr3(cr3, memory::USER_ADDR_LIMIT - 4096, PhysAddr::new(0x1000), 2, true).is_err());
    assert!(memory::map_user_phys_range_in_cr3(cr3, user_va, PhysAddr::new(0x1000), 1, true).is_err());

    dispose_headless(pid);
    // old_pa was unmapped by handle_cow_fault (shared CoW origin); free it here to keep frame baseline exact.
    memory::user_free_frame(PhysFrame::containing_address(old_pa));
    assert_eq!(memory::get_memory_stats().0, baseline, "cow_nx harden test leaked frames");
    serial_println!("[REGRESSION] PASS Harden CoW NO_EXECUTE & map_user_phys_range bounds");
}

fn test_per_process_fd_isolation_and_lseek() {
    use crate::fd::{
        cleanup_process_fds, close_for_pid, has_process_fd_table, lseek_for_pid, open_for_pid,
        process_fd_count, read_for_pid, write_for_pid, O_RDONLY, SEEK_CUR, SEEK_END, SEEK_SET,
    };

    let pid_a = 0x1001_0001u64;
    let pid_b = 0x1001_0002u64;
    cleanup_process_fds(pid_a);
    cleanup_process_fds(pid_b);

    assert_eq!(crate::irq_mutex::irq_locks_held(), 0);
    assert!(x86_64::instructions::interrupts::are_enabled());

    let fd_a1 = open_for_pid(pid_a, "/etc/hostname", O_RDONLY).expect("pid_a open hostname");
    let fd_a2 = open_for_pid(pid_a, "/bin/hello", O_RDONLY).expect("pid_a open /bin/hello");
    let fd_b1 = open_for_pid(pid_b, "/etc/version", O_RDONLY).expect("pid_b open version");
    assert!(fd_a1 >= 3 && fd_a2 >= 3 && fd_a1 != fd_a2);
    assert!(fd_b1 >= 3);
    assert_eq!(process_fd_count(pid_a), 2);
    assert_eq!(process_fd_count(pid_b), 1);

    // Cross-process isolation: pid_b cannot access or close pid_a's exclusive fd_a2
    let mut tmp = [0u8; 32];
    assert!(read_for_pid(pid_b, fd_a2, &mut tmp).is_err());
    assert!(write_for_pid(pid_b, fd_a2, b"x").is_err());
    assert!(lseek_for_pid(pid_b, fd_a2, 0, SEEK_SET).is_err());
    assert!(close_for_pid(pid_b, fd_a2).is_err());

    // Even with matching numeric fd (3), each process has isolated path and offset
    let n_a = read_for_pid(pid_a, fd_a1, &mut tmp).expect("pid_a read hostname");
    assert_eq!(&tmp[..n_a], b"sparkos\n");
    let mut tmp_b = [0u8; 32];
    let n_b = read_for_pid(pid_b, fd_b1, &mut tmp_b).expect("pid_b read version");
    assert_eq!(&tmp_b[..n_b], b"0.1.0-distro\n");

    // lseek + O_RDONLY write rejection + seeded binary ELF read
    assert_eq!(lseek_for_pid(pid_a, fd_a1, 0, SEEK_SET), Ok(0));
    assert_eq!(lseek_for_pid(pid_a, fd_a1, 2, SEEK_CUR), Ok(2));
    let n_tail = read_for_pid(pid_a, fd_a1, &mut tmp).expect("pid_a tail read");
    assert_eq!(&tmp[..n_tail], b"arkos\n");
    assert_eq!(lseek_for_pid(pid_a, fd_a1, 0, SEEK_END), Ok(8));
    assert!(lseek_for_pid(pid_a, fd_a1, 0, 99).is_err());
    assert!(lseek_for_pid(pid_a, fd_a1, -1, SEEK_SET).is_err());
    assert!(write_for_pid(pid_a, fd_a1, b"nope").is_err());

    let mut elf_hdr = [0u8; 4];
    assert_eq!(read_for_pid(pid_a, fd_a2, &mut elf_hdr), Ok(4));
    assert_eq!(&elf_hdr, b"\x7fELF");
    assert!(lseek_for_pid(pid_a, fd_a2, 0, SEEK_END).expect("seeded size") > 4);

    // Close last fd for pid_b drops its table entry; cleanup_process_fds clears pid_a completely
    close_for_pid(pid_b, fd_b1).expect("close pid_b fd_b1");
    assert!(!has_process_fd_table(pid_b));
    assert_eq!(process_fd_count(pid_b), 0);

    cleanup_process_fds(pid_a);
    assert!(!has_process_fd_table(pid_a));
    assert_eq!(process_fd_count(pid_a), 0);
    assert!(read_for_pid(pid_a, fd_a1, &mut tmp).is_err());
    assert!(close_for_pid(pid_a, fd_a1).is_err());

    assert_eq!(crate::irq_mutex::irq_locks_held(), 0);
    assert!(x86_64::instructions::interrupts::are_enabled());
    serial_println!("[REGRESSION] PASS Harden per-process FD isolation, lseek and cleanup");
}

fn test_abi_affinity_caperror_and_waitpid_encoding() {
    use spark_abi::cap::CapError;
    use spark_abi::errno::{
        AFFINITY_ANY, EACCES_RET, EAGAIN_RET, EINVAL_RET, ENOENT_RET, ENOMEM_RET, EQUOTA_RET,
        ESRCH_RET,
    };
    use spark_abi::{SYS_GETAFFINITY, SYS_SETAFFINITY, SYS_WAITPID};

    // 1. AFFINITY_ANY and CapError::to_errno_ret() ABI checks
    assert_eq!(AFFINITY_ANY, u32::MAX as u64);
    assert!((AFFINITY_ANY as i64) >= 0, "AFFINITY_ANY must have bit 63 == 0");

    assert_eq!(CapError::Invalid.to_errno(), spark_abi::errno::EINVAL);
    assert_eq!(CapError::Invalid.to_errno_ret(), EINVAL_RET);
    assert_eq!(CapError::Revoked.to_errno_ret(), EACCES_RET);
    assert_eq!(CapError::NoRights.to_errno_ret(), EACCES_RET);
    assert_eq!(CapError::NotFound.to_errno_ret(), ENOENT_RET);
    assert_eq!(CapError::Exhausted.to_errno_ret(), ENOMEM_RET);
    assert_eq!(CapError::AlreadyExists.to_errno_ret(), EAGAIN_RET);
    assert_eq!(CapError::QuotaExceeded.to_errno_ret(), EQUOTA_RET);
    for err in [
        CapError::Invalid,
        CapError::Revoked,
        CapError::NoRights,
        CapError::NotFound,
        CapError::Exhausted,
        CapError::AlreadyExists,
        CapError::QuotaExceeded,
    ] {
        assert!((err.to_errno_ret() as i64) < 0);
    }

    // 2. Syscall dispatcher checks for SYS_GETAFFINITY / SYS_SETAFFINITY / SYS_WAITPID
    let baseline = memory::get_memory_stats().0;
    let cr3 = memory::clone_active_cr3().expect("harden ABI CR3");
    process::set_preemption_enabled(false);
    let pid = process::create_user_process(
        "harden-abi",
        memory::USER_ADDR_BASE,
        memory::USER_STACK_TOP,
        cr3,
        crate::gdt::GDT.1.user_code_selector.0,
        crate::gdt::GDT.1.user_data_selector.0,
    );
    process::remove_process_from_ready(pid);
    process::set_preemption_enabled(true);

    // Default affinity -> AFFINITY_ANY
    assert_eq!(
        crate::syscall::syscall_dispatcher(SYS_GETAFFINITY, pid, 0, 0, 0, 0),
        AFFINITY_ANY
    );
    // Pin to CPU 0 and read back
    assert_eq!(
        crate::syscall::syscall_dispatcher(SYS_SETAFFINITY, pid, 0, 0, 0, 0),
        0
    );
    assert_eq!(
        crate::syscall::syscall_dispatcher(SYS_GETAFFINITY, pid, 0, 0, 0, 0),
        0
    );
    // Reset with AFFINITY_ANY
    assert_eq!(
        crate::syscall::syscall_dispatcher(SYS_SETAFFINITY, pid, AFFINITY_ANY, 0, 0, 0),
        0
    );
    assert_eq!(
        crate::syscall::syscall_dispatcher(SYS_GETAFFINITY, pid, 0, 0, 0, 0),
        AFFINITY_ANY
    );
    // Backward-compatible u64::MAX clears affinity too
    assert_eq!(
        crate::syscall::syscall_dispatcher(SYS_SETAFFINITY, pid, 0, 0, 0, 0),
        0
    );
    assert_eq!(
        crate::syscall::syscall_dispatcher(SYS_SETAFFINITY, pid, u64::MAX, 0, 0, 0),
        0
    );
    assert_eq!(
        crate::syscall::syscall_dispatcher(SYS_GETAFFINITY, pid, 0, 0, 0, 0),
        AFFINITY_ANY
    );
    // Invalid CPU -> EINVAL_RET; missing PID -> ESRCH_RET
    assert_eq!(
        crate::syscall::syscall_dispatcher(SYS_SETAFFINITY, pid, 999, 0, 0, 0),
        EINVAL_RET
    );
    assert_eq!(
        crate::syscall::syscall_dispatcher(SYS_SETAFFINITY, 0xDEAD_BEEF, 0, 0, 0, 0),
        ESRCH_RET
    );
    assert_eq!(
        crate::syscall::syscall_dispatcher(SYS_GETAFFINITY, 0xDEAD_BEEF, 0, 0, 0, 0),
        ESRCH_RET
    );

    // SYS_WAITPID while running -> EAGAIN_RET; missing -> ENOENT_RET
    assert_eq!(
        crate::syscall::syscall_dispatcher(SYS_WAITPID, pid, 0, 0, 0, 0),
        EAGAIN_RET
    );
    assert_eq!(
        crate::syscall::syscall_dispatcher(SYS_WAITPID, 0xDEAD_BEEF, 0, 0, 0, 0),
        ENOENT_RET
    );

    // SYS_WAITPID masks exit_code with 0x7FFF_FFFF so bit 63 == 0 even for u64::MAX
    {
        let mut sched = process::SCHEDULER.lock();
        let proc = sched.get_process_mut(pid).expect("harden-abi process");
        proc.exited = true;
        proc.exit_code = u64::MAX;
    }
    let wait_ret = crate::syscall::syscall_dispatcher(SYS_WAITPID, pid, 0, 0, 0, 0);
    assert_eq!(wait_ret, 0x7FFF_FFFF);
    assert!((wait_ret as i64) >= 0, "SYS_WAITPID must clear bit 63");

    dispose_headless(pid);
    assert_eq!(memory::get_memory_stats().0, baseline, "ABI harden test leaked frames");
    serial_println!("[REGRESSION] PASS Harden AFFINITY_ANY, CapError::to_errno_ret & SYS_WAITPID encoding");
}

fn test_smap_and_copy_user_helpers() {
    let baseline = memory::get_memory_stats().0;
    let smap = memory::smap_enabled();

    // Outside SmapGuard, EFLAGS.AC must always be 0.
    assert!(!crate::sec_mem::is_ac_set(), "EFLAGS.AC must be 0 outside SmapGuard");

    // Verify SmapGuard toggles AC only when SMAP is active and supports nesting safely.
    {
        let _outer = crate::sec_mem::SmapGuard::enter();
        assert_eq!(crate::sec_mem::is_ac_set(), smap);
        {
            let _inner = crate::sec_mem::SmapGuard::enter();
            assert_eq!(crate::sec_mem::is_ac_set(), smap);
        }
        assert_eq!(
            crate::sec_mem::is_ac_set(),
            smap,
            "dropping inner SmapGuard must preserve outer AC window"
        );
    }
    assert!(!crate::sec_mem::is_ac_set(), "EFLAGS.AC must be cleared after SmapGuard drop");

    // Negative paths for copy_from_user_vec and copy_to_user / copy_from_user
    assert!(crate::sec_mem::copy_from_user_vec(0, 8, 64).is_err());
    assert!(crate::sec_mem::copy_from_user_vec(0xFFFF_8000_0000_0000, 8, 64).is_err());
    assert!(crate::sec_mem::copy_from_user_vec(memory::USER_ADDR_BASE, 128, 64).is_err());
    assert!(crate::sec_mem::copy_from_user_vec(memory::USER_ADDR_BASE + 0x40_000, 8, 64).is_err());
    assert!(crate::sec_mem::copy_from_user_vec(memory::USER_ADDR_BASE, usize::MAX, usize::MAX).is_err());
    assert_eq!(crate::sec_mem::copy_from_user_vec(0, 0, 64), Ok(alloc::vec::Vec::new()));
    assert!(!crate::sec_mem::is_ac_set());

    // Headless CR3 with RW and RO mapped user pages
    let cr3 = memory::clone_active_cr3().expect("harden SMAP CR3");
    process::set_preemption_enabled(false);
    let pid = process::create_user_process(
        "harden-smap",
        memory::USER_ADDR_BASE,
        memory::USER_STACK_TOP,
        cr3,
        crate::gdt::GDT.1.user_code_selector.0,
        crate::gdt::GDT.1.user_data_selector.0,
    );
    process::remove_process_from_ready(pid);
    process::set_preemption_enabled(true);

    let user_rw = memory::USER_ADDR_BASE + 0x20_000;
    let user_ro = memory::USER_ADDR_BASE + 0x22_000;
    assert!(memory::map_user_page_in_cr3(cr3, user_rw, true).is_ok());
    assert!(memory::map_user_page_in_cr3(cr3, user_ro, false).is_ok());
    let ro_pa = memory::translate_page_in_cr3(cr3, user_ro).expect("mapped RO page");
    let phys_off = unsafe { crate::memory::PHYS_OFFSET };
    unsafe {
        let ro_base = (phys_off + ro_pa.as_u64()) as *mut u8;
        core::ptr::copy_nonoverlapping(b"ro-ok".as_ptr(), ro_base, 5);
    }

    let (prev_frame, prev_flags) = x86_64::registers::control::Cr3::read();
    unsafe {
        x86_64::registers::control::Cr3::write(
            x86_64::structures::paging::PhysFrame::containing_address(x86_64::PhysAddr::new(cr3)),
            x86_64::registers::control::Cr3Flags::empty(),
        );
    }

    // Roundtrip copy_to_user / copy_from_user / copy_from_user_vec on mapped RW page
    let payload = b"smap-guard-ok";
    assert!(crate::sec_mem::copy_to_user(user_rw, payload).is_ok());
    let mut readback = [0u8; 13];
    assert!(crate::sec_mem::copy_from_user(user_rw, &mut readback).is_ok());
    assert_eq!(&readback, payload);
    assert_eq!(
        crate::sec_mem::copy_from_user_vec(user_rw, payload.len(), 64).as_deref(),
        Ok(payload.as_slice())
    );
    assert!(crate::sec_mem::copy_from_user_vec(user_rw, payload.len(), 8).is_err());

    // Read-only user page allows copy_from_user but rejects copy_to_user without faulting
    let mut ro_buf = [0u8; 5];
    assert!(crate::sec_mem::copy_from_user(user_ro, &mut ro_buf).is_ok());
    assert_eq!(&ro_buf, b"ro-ok");
    assert!(crate::sec_mem::copy_to_user(user_ro, b"nope!").is_err());

    // Straddling mapped -> unmapped boundary must fail cleanly without touching unmapped memory
    assert!(crate::sec_mem::copy_from_user_vec(user_rw + 4092, 8, 64).is_err());
    assert!(crate::sec_mem::copy_to_user(user_rw + 4092, b"12345678").is_err());
    assert!(!crate::sec_mem::is_ac_set(), "EFLAGS.AC leaked after copy helpers");

    unsafe {
        x86_64::registers::control::Cr3::write(prev_frame, prev_flags);
    }

    dispose_headless(pid);
    assert_eq!(memory::get_memory_stats().0, baseline, "smap harden test leaked frames");
    serial_println!(
        "[REGRESSION] PASS Harden SMAP SmapGuard, copy_from_user_vec & AC=0 (smap={})",
        smap
    );
}

fn test_socket_fd_base_and_close() {
    use crate::net_socket::{close_socket_fd, sys_socket, SOCKET_FD_BASE};

    let ret = sys_socket(2, 2); // AF_INET, UDP
    let signed = ret as i64;
    assert!(
        signed >= 0,
        "sys_socket(2, 2) returned negative errno {}",
        signed
    );
    let fd = ret as usize;
    assert!(
        fd >= SOCKET_FD_BASE && fd >= 1024,
        "socket fd {} must be >= SOCKET_FD_BASE (1024)",
        fd
    );
    assert!(
        close_socket_fd(fd),
        "close_socket_fd({}) must return true on first close",
        fd
    );
    assert!(
        !close_socket_fd(fd),
        "close_socket_fd({}) must return false on second close",
        fd
    );
    let _ = crate::syscall_cap::remove_fd_from_current(fd as u32);
    serial_println!(
        "[REGRESSION] PASS Harden socket fd >= 1024 (fd={}) and close_socket_fd idempotency",
        fd
    );
}

fn spawn_raw_ring3_loop(name: &str, code: &[u8], runnable: bool) -> u64 {
    let cr3 = memory::clone_active_cr3().expect("clone_active_cr3 for ring3 signal test");
    let code_va = memory::USER_ADDR_BASE;
    let stack_base = memory::USER_STACK_TOP - 4096;
    // Code page must be non-writable so NX is NOT set (W^X).
    memory::map_user_page_in_cr3(cr3, code_va, false).expect("map ring3 code page");
    memory::map_user_page_in_cr3(cr3, stack_base, true).expect("map ring3 stack page");
    memory::write_user_region_in_cr3(cr3, code_va, code, code.len() as u64);
    if !runnable {
        process::set_preemption_enabled(false);
    }
    let pid = process::create_user_process(
        name,
        code_va,
        memory::USER_STACK_TOP,
        cr3,
        crate::gdt::GDT.1.user_code_selector.0,
        crate::gdt::GDT.1.user_data_selector.0,
    );
    if !runnable {
        process::remove_process_from_ready(pid);
        process::set_preemption_enabled(true);
    }
    pid
}

static SIGKILL_TARGET_PID: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static SIGTERM_TARGET_PID: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

extern "C" fn kill_target_after_delay() {
    process::sleep_ms(15);
    let pid = SIGKILL_TARGET_PID.load(core::sync::atomic::Ordering::Acquire);
    let _ = process::send_signal(pid, process::SIGKILL);
    process::exit_current();
}

extern "C" fn term_target_after_delay() {
    process::sleep_ms(15);
    let pid = SIGTERM_TARGET_PID.load(core::sync::atomic::Ordering::Acquire);
    let _ = process::send_signal(pid, process::SIGTERM);
    process::exit_current();
}

fn test_sigkill_reclaims_frames_and_wakes_waitpid() {
    let baseline = memory::get_memory_stats().0;

    // 1. SIGKILL on an offline/non-running Ring-3 process (Blocked/Ready)
    let pid_offline = spawn_raw_ring3_loop("harden-sigkill-off", &[0xEB, 0xFE], false); // jmp $
    process::send_signal(pid_offline, process::SIGKILL).expect("SIGKILL offline process");
    let status_off = process::waitpid(pid_offline).expect("waitpid offline SIGKILL");
    assert_eq!(status_off, 128 + process::SIGKILL as u64);
    assert_eq!(
        memory::get_memory_stats().0,
        baseline,
        "offline SIGKILL leaked user_cr3/frames"
    );

    // 2. SIGKILL on a running Ring-3 process (wakes waitpid + reclaims all frames)
    let pid_live = spawn_raw_ring3_loop("harden-sigkill-live", &[0xEB, 0xFE], true); // jmp $
    SIGKILL_TARGET_PID.store(pid_live, core::sync::atomic::Ordering::Release);
    let killer = process::create_kernel_process("harden-sigkill-helper", kill_target_after_delay);
    let status_live = process::waitpid(pid_live).expect("waitpid live SIGKILL");
    assert_eq!(status_live, 128 + process::SIGKILL as u64);
    let _ = process::waitpid(killer);
    assert_eq!(
        memory::get_memory_stats().0,
        baseline,
        "live SIGKILL leaked user_cr3/frames"
    );

    serial_println!("[REGRESSION] PASS Harden SIGKILL reclaims 100% frames and wakes waitpid");
}

fn test_sigcont_does_not_corrupt_blocked_process() {
    let baseline = memory::get_memory_stats().0;
    let pid = spawn_raw_ring3_loop("harden-sigcont-blk", &[0xEB, 0xFE], false);

    // Put process into Blocked state with Sleep reason (not Stopped).
    {
        let mut s = process::SCHEDULER.lock();
        if let Some(p) = s.get_process_mut(pid) {
            p.state = process::ProcessState::Blocked;
            p.block_reason = Some(process::BlockReason::Sleep(u64::MAX));
        }
    }

    process::send_signal(pid, process::SIGCONT).expect("SIGCONT on Blocked process");

    {
        let s = process::SCHEDULER.lock();
        let p = s.get_process(pid).expect("process must still exist");
        assert_eq!(
            p.state,
            process::ProcessState::Blocked,
            "SIGCONT must NOT resume a Blocked process"
        );
        assert_eq!(
            p.block_reason,
            Some(process::BlockReason::Sleep(u64::MAX)),
            "SIGCONT must NOT clear block_reason of a Blocked process"
        );
    }

    // Verify SIGSTOP -> Stopped, then SIGCONT -> Ready works properly.
    process::send_signal(pid, process::SIGSTOP).expect("SIGSTOP");
    {
        let s = process::SCHEDULER.lock();
        let p = s.get_process(pid).expect("process must exist");
        assert_eq!(p.state, process::ProcessState::Stopped);
    }
    process::send_signal(pid, process::SIGCONT).expect("SIGCONT on Stopped process");
    {
        let s = process::SCHEDULER.lock();
        let p = s.get_process(pid).expect("process must exist");
        assert_eq!(p.state, process::ProcessState::Ready);
    }

    process::send_signal(pid, process::SIGKILL).expect("cleanup SIGKILL");
    assert_eq!(
        process::waitpid(pid).expect("waitpid sigcont test"),
        128 + process::SIGKILL as u64
    );
    assert_eq!(memory::get_memory_stats().0, baseline);
    serial_println!("[REGRESSION] PASS Harden SIGCONT preserves Blocked and resumes Stopped");
}

fn test_sigaction_and_sigterm_ring3_delivery() {
    let baseline = memory::get_memory_stats().0;

    // 1. Default SIGTERM without handler terminates with 128 + SIGTERM (143).
    let pid_dfl = spawn_raw_ring3_loop("harden-sigterm-dfl", &[0xEB, 0xFE], true); // jmp $
    SIGTERM_TARGET_PID.store(pid_dfl, core::sync::atomic::Ordering::Release);
    let helper_dfl = process::create_kernel_process("harden-sigterm-h1", term_target_after_delay);
    let status_dfl = process::waitpid(pid_dfl).expect("waitpid default SIGTERM");
    assert_eq!(status_dfl, 128 + process::SIGTERM as u64);
    let _ = process::waitpid(helper_dfl);
    assert_eq!(memory::get_memory_stats().0, baseline);

    // 2. SYS_SIGACTION + send_signal(pid, SIGTERM) invokes Ring-3 handler with sig in RDI.
    let handler_va = memory::USER_ADDR_BASE + 0x100;
    let cr3 = memory::clone_active_cr3().expect("clone_active_cr3 for sigaction test");
    let code_va = memory::USER_ADDR_BASE;
    let stack_base = memory::USER_STACK_TOP - 4096;
    // Code page must be non-writable so NX is NOT set (W^X).
    memory::map_user_page_in_cr3(cr3, code_va, false).expect("map sigaction code");
    memory::map_user_page_in_cr3(cr3, stack_base, true).expect("map sigaction stack");

    // main:
    //   mov eax, 45 (SYS_SIGACTION)
    //   mov edi, 15 (SIGTERM)
    //   movabs rsi, handler_va
    //   int 0x80
    // loop:
    //   mov eax, 9 (SYS_YIELD)
    //   int 0x80
    //   jmp short loop
    let mut main_code = [0u8; 31];
    main_code[0..5].copy_from_slice(&[0xB8, 45, 0, 0, 0]);
    main_code[5..10].copy_from_slice(&[0xBF, 15, 0, 0, 0]);
    main_code[10..12].copy_from_slice(&[0x48, 0xBE]);
    main_code[12..20].copy_from_slice(&handler_va.to_le_bytes());
    main_code[20..22].copy_from_slice(&[0xCD, 0x80]);
    main_code[22..27].copy_from_slice(&[0xB8, 9, 0, 0, 0]);
    main_code[27..29].copy_from_slice(&[0xCD, 0x80]);
    main_code[29..31].copy_from_slice(&[0xEB, 0xF7]);
    memory::write_user_region_in_cr3(cr3, code_va, &main_code, main_code.len() as u64);

    // handler(sig in rdi):
    //   add rdi, 100
    //   mov eax, 1 (SYS_EXIT)
    //   int 0x80
    //   jmp $
    let handler_code: [u8; 13] = [
        0x48, 0x83, 0xC7, 100, // add rdi, 100
        0xB8, 1, 0, 0, 0,      // mov eax, 1
        0xCD, 0x80,            // int 0x80
        0xEB, 0xFE,            // jmp $
    ];
    memory::write_user_region_in_cr3(cr3, handler_va, &handler_code, handler_code.len() as u64);

    let pid_hdl = process::create_user_process(
        "harden-sigaction",
        code_va,
        memory::USER_STACK_TOP,
        cr3,
        crate::gdt::GDT.1.user_code_selector.0,
        crate::gdt::GDT.1.user_data_selector.0,
    );
    SIGTERM_TARGET_PID.store(pid_hdl, core::sync::atomic::Ordering::Release);
    let helper_hdl = process::create_kernel_process("harden-sigterm-h2", term_target_after_delay);
    let status_hdl = process::waitpid(pid_hdl).expect("waitpid sigaction handler");
    assert_eq!(
        status_hdl,
        100 + process::SIGTERM as u64,
        "Ring-3 signal handler must run with sig=15 in RDI and exit with 115"
    );
    let _ = process::waitpid(helper_hdl);
    assert_eq!(memory::get_memory_stats().0, baseline);

    serial_println!("[REGRESSION] PASS Harden SYS_SIGACTION + SIGTERM Ring-3 handler delivery");
}

fn spawn_ring3_machine_code(name: &str, code: &[u8]) -> u64 {
    let cr3 = memory::clone_active_cr3().expect("clone_active_cr3 for ring3 test");
    let code_va = memory::USER_ADDR_BASE;
    let stack_base = memory::USER_STACK_TOP - 4096;
    memory::map_user_page_in_cr3(cr3, code_va, false).expect("map ring3 test code");
    memory::map_user_page_in_cr3(cr3, stack_base, true).expect("map ring3 test stack");
    memory::write_user_region_in_cr3(cr3, code_va, code, code.len() as u64);
    process::create_user_process(
        name,
        code_va,
        memory::USER_STACK_TOP,
        cr3,
        crate::gdt::GDT.1.user_code_selector.0,
        crate::gdt::GDT.1.user_data_selector.0,
    )
}

fn test_net_frame_and_kill_waitpid_ring3_auth() {
    use spark_abi::errno::{EACCES_RET, EAGAIN_RET, ENOENT_RET, EPERM_RET};
    use spark_abi::syscall::{SYS_EXIT, SYS_KILL, SYS_NET_RECV_FRAME, SYS_NET_SEND_FRAME, SYS_WAITPID};

    let baseline = memory::get_memory_stats().0;
    let buf_va = memory::USER_STACK_TOP - 256;

    // Dummy stopped target process (not a child of the Ring-3 caller).
    let target_cr3 = memory::clone_active_cr3().expect("target cr3");
    process::set_preemption_enabled(false);
    let target_pid = process::create_user_process(
        "harden-auth-target",
        memory::USER_ADDR_BASE,
        memory::USER_STACK_TOP,
        target_cr3,
        crate::gdt::GDT.1.user_code_selector.0,
        crate::gdt::GDT.1.user_data_selector.0,
    );
    process::remove_process_from_ready(target_pid);
    process::set_preemption_enabled(true);

    // Ring-3 caller without Device+IO or Process+DESTROY caps:
    // 1) SYS_NET_SEND_FRAME(buf_va, 16) -> must return EACCES_RET (-13)
    // 2) SYS_NET_RECV_FRAME(buf_va, 16) -> must return EACCES_RET (-13)
    // 3) SYS_KILL(target_pid, 9)        -> must return EPERM_RET (-1)
    // 4) SYS_WAITPID(target_pid)        -> must return EPERM_RET (-1)
    // Exits with 0 on success, or step index (1..4) on failure.
    let mut code = alloc::vec::Vec::new();
    let emit_fail_exit = |c: &mut alloc::vec::Vec<u8>, code_val: u8| {
        c.extend_from_slice(&[0xBF, code_val, 0, 0, 0]); // mov edi, code_val
        c.extend_from_slice(&[0xB8, SYS_EXIT as u8, 0, 0, 0]); // mov eax, SYS_EXIT
        c.extend_from_slice(&[0xCD, 0x80]); // int 0x80
    };

    // 1) SYS_NET_SEND_FRAME(buf_va, 16)
    code.extend_from_slice(&[0xB8, SYS_NET_SEND_FRAME as u8, 0, 0, 0]);
    code.extend_from_slice(&[0x48, 0xBF]);
    code.extend_from_slice(&buf_va.to_le_bytes());
    code.extend_from_slice(&[0xBE, 16, 0, 0, 0]);
    code.extend_from_slice(&[0xCD, 0x80]);
    code.extend_from_slice(&[0x48, 0x83, 0xF8, EACCES_RET as i8 as u8]); // cmp rax, -13
    code.extend_from_slice(&[0x74, 12]); // je +12
    emit_fail_exit(&mut code, 1);

    // 2) SYS_NET_RECV_FRAME(buf_va, 16)
    code.extend_from_slice(&[0xB8, SYS_NET_RECV_FRAME as u8, 0, 0, 0]);
    code.extend_from_slice(&[0x48, 0xBF]);
    code.extend_from_slice(&buf_va.to_le_bytes());
    code.extend_from_slice(&[0xBE, 16, 0, 0, 0]);
    code.extend_from_slice(&[0xCD, 0x80]);
    code.extend_from_slice(&[0x48, 0x83, 0xF8, EACCES_RET as i8 as u8]); // cmp rax, -13
    code.extend_from_slice(&[0x74, 12]); // je +12
    emit_fail_exit(&mut code, 2);

    // 3) SYS_KILL(target_pid, 9)
    code.extend_from_slice(&[0xB8, SYS_KILL as u8, 0, 0, 0]);
    code.extend_from_slice(&[0x48, 0xBF]);
    code.extend_from_slice(&target_pid.to_le_bytes());
    code.extend_from_slice(&[0xBE, 9, 0, 0, 0]);
    code.extend_from_slice(&[0xCD, 0x80]);
    code.extend_from_slice(&[0x48, 0x83, 0xF8, EPERM_RET as i8 as u8]); // cmp rax, -1
    code.extend_from_slice(&[0x74, 12]); // je +12
    emit_fail_exit(&mut code, 3);

    // 4) SYS_WAITPID(target_pid)
    code.extend_from_slice(&[0xB8, SYS_WAITPID as u8, 0, 0, 0]);
    code.extend_from_slice(&[0x48, 0xBF]);
    code.extend_from_slice(&target_pid.to_le_bytes());
    code.extend_from_slice(&[0xCD, 0x80]);
    code.extend_from_slice(&[0x48, 0x83, 0xF8, EPERM_RET as i8 as u8]); // cmp rax, -1
    code.extend_from_slice(&[0x74, 12]); // je +12
    emit_fail_exit(&mut code, 4);

    emit_fail_exit(&mut code, 0);

    let caller_pid = spawn_ring3_machine_code("harden-auth-caller", &code);
    let status = process::waitpid(caller_pid).expect("waitpid harden-auth-caller");
    assert_eq!(status, 0, "Unauthorized Ring-3 net/kill/waitpid check failed at step {}", status);

    // Positive net cap gate check: grant ObjectKind::Device + Rights::IO, verify SYS_NET_RECV_FRAME
    // passes capability check (returns EAGAIN_RET when RX ring is empty, not EACCES_RET).
    let mut pos_code = alloc::vec::Vec::new();
    pos_code.extend_from_slice(&[0xB8, SYS_NET_RECV_FRAME as u8, 0, 0, 0]);
    pos_code.extend_from_slice(&[0x48, 0xBF]);
    pos_code.extend_from_slice(&buf_va.to_le_bytes());
    pos_code.extend_from_slice(&[0xBE, 16, 0, 0, 0]);
    pos_code.extend_from_slice(&[0xCD, 0x80]);
    pos_code.extend_from_slice(&[0x48, 0x83, 0xF8, EACCES_RET as i8 as u8]);
    pos_code.extend_from_slice(&[0x75, 12]); // jne +12 (not EACCES_RET)
    emit_fail_exit(&mut pos_code, 5);
    emit_fail_exit(&mut pos_code, 0);

    let dev_cap = crate::cap::create_object(crate::cap::ObjectKind::Device).expect("dev cap");
    let dev_io = crate::cap::grant(dev_cap, crate::cap::Rights::IO).expect("dev io cap");
    let _ = crate::cap::close(dev_cap);

    let cr3_pos = memory::clone_active_cr3().expect("clone_active_cr3 pos");
    memory::map_user_page_in_cr3(cr3_pos, memory::USER_ADDR_BASE, false).expect("map pos code");
    memory::map_user_page_in_cr3(cr3_pos, memory::USER_STACK_TOP - 4096, true).expect("map pos stack");
    memory::write_user_region_in_cr3(cr3_pos, memory::USER_ADDR_BASE, &pos_code, pos_code.len() as u64);
    process::set_preemption_enabled(false);
    let pos_pid = process::create_user_process(
        "harden-net-pos",
        memory::USER_ADDR_BASE,
        memory::USER_STACK_TOP,
        cr3_pos,
        crate::gdt::GDT.1.user_code_selector.0,
        crate::gdt::GDT.1.user_data_selector.0,
    );
    let _ = process::with_cap_table(pos_pid, |t| t.push((50, dev_io)));
    process::set_preemption_enabled(true);
    let pos_status = process::waitpid(pos_pid).expect("waitpid harden-net-pos");
    assert_eq!(pos_status, 0, "Authorized Device+IO SYS_NET_RECV_FRAME should not return EACCES_RET");

    // SYS_WAITPID on_cpu & double-reap checks
    {
        let mut sched = process::SCHEDULER.lock();
        let p = sched.get_process_mut(target_pid).expect("target_pid");
        p.exited = true;
        p.exit_code = 42;
        p.on_cpu = Some(0);
    }
    assert_eq!(
        crate::syscall::syscall_dispatcher(SYS_WAITPID, target_pid, 0, 0, 0, 0),
        EAGAIN_RET,
        "SYS_WAITPID must return EAGAIN_RET while target is still on_cpu"
    );
    {
        let mut sched = process::SCHEDULER.lock();
        let p = sched.get_process_mut(target_pid).expect("target_pid");
        p.on_cpu = None;
    }
    assert_eq!(
        crate::syscall::syscall_dispatcher(SYS_WAITPID, target_pid, 0, 0, 0, 0),
        42
    );
    assert_eq!(
        crate::syscall::syscall_dispatcher(SYS_WAITPID, target_pid, 0, 0, 0, 0),
        ENOENT_RET,
        "SYS_WAITPID must return ENOENT_RET on double-reap"
    );

    dispose_headless(target_pid);
    assert_eq!(memory::get_memory_stats().0, baseline, "net/kill/waitpid auth test leaked frames");
    serial_println!("[REGRESSION] PASS Harden SYS_NET_* Device+IO, SYS_KILL EPERM & SYS_WAITPID auth/reap");
}

fn test_service_attenuation_and_hijack_defense() {
    use crate::cap::{self, ObjectKind, Rights};
    use crate::service::{
        ServiceDefinition, ServiceManager, ServiceRequest, ServiceState, RestartPolicy,
        SVC_OP_LOOKUP, SVC_OP_RECONNECT, SVC_OP_REGISTER,
    };

    let ep_cap = cap::create_object(ObjectKind::Endpoint).expect("create ep cap");
    let mut mgr = ServiceManager::new();
    mgr.register(ServiceDefinition {
        name: alloc::string::String::from("att_svc"),
        path: alloc::string::String::from("att_svc"),
        dependencies: alloc::vec::Vec::new(),
        restart_policy: RestartPolicy::Always,
        is_critical: false,
        max_retries: 1,
    })
    .unwrap();

    // Register via caller_pid = 100 (synthetic unit-test PID) with full ep_cap
    let mut reg_req = ServiceRequest::empty();
    reg_req.opcode = SVC_OP_REGISTER;
    reg_req.client_pid = 100;
    reg_req.extra = 10;
    reg_req.set_name("att_svc");
    let (r_reg, _) = mgr.dispatch_request_for_caller(100, &reg_req, Some(ep_cap));
    assert!(r_reg.is_ok());

    // SVC_OP_LOOKUP must return attenuated cap (Rights::WRITE only, no READ/DESTROY)
    let mut lookup_req = ServiceRequest::empty();
    lookup_req.opcode = SVC_OP_LOOKUP;
    lookup_req.client_pid = 200;
    lookup_req.set_name("att_svc");
    let (r_lu, lu_cap) = mgr.dispatch_request_for_caller(200, &lookup_req, None);
    assert!(r_lu.is_ok());
    let lu_handle = lu_cap.expect("SVC_OP_LOOKUP must return cap");
    assert!(cap::check_rights(lu_handle, Rights::WRITE).is_ok());
    assert!(cap::check_rights(lu_handle, Rights::READ).is_err(), "attenuated cap must NOT have READ");
    assert!(cap::check_rights(lu_handle, Rights::DESTROY).is_err(), "attenuated cap must NOT have DESTROY");
    let _ = cap::close(lu_handle);

    // SVC_OP_RECONNECT must also return attenuated cap
    let mut rec_req = ServiceRequest::empty();
    rec_req.opcode = SVC_OP_RECONNECT;
    rec_req.client_pid = 200;
    rec_req.extra = 0;
    rec_req.set_name("att_svc");
    let (r_rec, rec_cap) = mgr.dispatch_request_for_caller(200, &rec_req, None);
    assert!(r_rec.is_ok());
    let rec_handle = rec_cap.expect("SVC_OP_RECONNECT must return cap");
    assert!(cap::check_rights(rec_handle, Rights::WRITE).is_ok());
    assert!(cap::check_rights(rec_handle, Rights::READ).is_err());
    let _ = cap::close(rec_handle);

    // Crash -> Restarting (pid = None): hijacking by another PID must fail with EPERM
    let _ = mgr.handle_process_exit(100, 1);
    assert_eq!(mgr.services[0].state, ServiceState::Restarting);
    let mut hijack_req = ServiceRequest::empty();
    hijack_req.opcode = SVC_OP_REGISTER;
    hijack_req.client_pid = 300;
    hijack_req.extra = 11;
    hijack_req.set_name("att_svc");
    let (r_hijack_restart, _) = mgr.dispatch_request_for_caller(300, &hijack_req, None);
    assert_eq!(r_hijack_restart.status, spark_abi::errno::EPERM as u32);

    // Bring back and crash again -> Failed (max_retries=1): hijacking must fail with EPERM
    mgr.set_service_ready("att_svc", 100, 10, Some(ep_cap)).unwrap();
    let _ = mgr.handle_process_exit(100, 1);
    assert_eq!(mgr.services[0].state, ServiceState::Failed);
    let (r_hijack_fail, _) = mgr.dispatch_request_for_caller(300, &hijack_req, None);
    assert_eq!(r_hijack_fail.status, spark_abi::errno::EPERM as u32);

    // Real process without ep_id in cap_table cannot register that ep_id
    let cr3 = memory::clone_active_cr3().expect("svc ep owner cr3");
    process::set_preemption_enabled(false);
    let real_pid = process::create_user_process(
        "harden-svc-ep",
        memory::USER_ADDR_BASE,
        memory::USER_STACK_TOP,
        cr3,
        crate::gdt::GDT.1.user_code_selector.0,
        crate::gdt::GDT.1.user_data_selector.0,
    );
    process::remove_process_from_ready(real_pid);
    process::set_preemption_enabled(true);
    let mut unowned_req = ServiceRequest::empty();
    unowned_req.opcode = SVC_OP_REGISTER;
    unowned_req.client_pid = real_pid;
    unowned_req.extra = 999; // not in real_pid's cap_table
    unowned_req.set_name("unowned_svc");
    let (r_unowned, _) = mgr.dispatch_request_for_caller(real_pid, &unowned_req, None);
    assert_eq!(r_unowned.status, spark_abi::errno::EPERM as u32);
    dispose_headless(real_pid);

    let _ = cap::close(ep_cap);
    serial_println!("[REGRESSION] PASS Harden ServiceManager cap attenuation & Restarting/Failed hijack defense");
}

fn test_ipc_transfer_removes_sender_cap_slot() {
    use spark_abi::errno::EACCES_RET;
    use spark_abi::syscall::{SYS_CLOSE, SYS_EXIT, SYS_IPC_SEND};

    let baseline = memory::get_memory_stats().0;
    let attach_slot = 20u32;

    let (ep_id, ep_cap) = crate::ipc::create_raw_endpoint(8).expect("create_raw_endpoint for transfer test");
    let sender_ep_cap = crate::cap::grant(ep_cap, crate::cap::Rights::WRITE).expect("grant sender_ep_cap");
    let mem_cap = crate::cap::create_object(crate::cap::ObjectKind::Memory).expect("create mem_cap");

    let buf_va = memory::USER_STACK_TOP - 128;
    // 1) SYS_IPC_SEND(ep_id, buf_va, 4, attach_slot, 1 /* TransferMode::Transfer */) -> must return 0
    // 2) SYS_CLOSE(attach_slot) -> must return EACCES_RET (-13) because attach_slot was removed!
    let mut code = alloc::vec::Vec::new();
    let emit_fail_exit = |c: &mut alloc::vec::Vec<u8>, code_val: u8| {
        c.extend_from_slice(&[0xBF, code_val, 0, 0, 0]);
        c.extend_from_slice(&[0xB8, SYS_EXIT as u8, 0, 0, 0]);
        c.extend_from_slice(&[0xCD, 0x80]);
    };

    // SYS_IPC_SEND(rdi=ep_id, rsi=buf_va, rdx=4, r10=attach_slot, r8=1)
    code.extend_from_slice(&[0xB8, SYS_IPC_SEND as u8, 0, 0, 0]);
    code.extend_from_slice(&[0xBF]);
    code.extend_from_slice(&ep_id.to_le_bytes());
    code.extend_from_slice(&[0x48, 0xBE]);
    code.extend_from_slice(&buf_va.to_le_bytes());
    code.extend_from_slice(&[0xBA, 4, 0, 0, 0]); // mov edx, 4
    code.extend_from_slice(&[0x41, 0xBA]); // mov r10d, attach_slot
    code.extend_from_slice(&attach_slot.to_le_bytes());
    code.extend_from_slice(&[0x41, 0xB8, 1, 0, 0, 0]); // mov r8d, 1 (Transfer)
    code.extend_from_slice(&[0xCD, 0x80]);
    code.extend_from_slice(&[0x48, 0x85, 0xC0]); // test rax, rax
    code.extend_from_slice(&[0x74, 12]); // je +12
    emit_fail_exit(&mut code, 1);

    // SYS_CLOSE(attach_slot) -> must return EACCES_RET (-13)
    code.extend_from_slice(&[0xB8, SYS_CLOSE as u8, 0, 0, 0]);
    code.extend_from_slice(&[0xBF]);
    code.extend_from_slice(&attach_slot.to_le_bytes());
    code.extend_from_slice(&[0xCD, 0x80]);
    code.extend_from_slice(&[0x48, 0x83, 0xF8, EACCES_RET as i8 as u8]);
    code.extend_from_slice(&[0x74, 12]); // je +12
    emit_fail_exit(&mut code, 2);

    emit_fail_exit(&mut code, 0);

    let cr3 = memory::clone_active_cr3().expect("clone_active_cr3 transfer");
    memory::map_user_page_in_cr3(cr3, memory::USER_ADDR_BASE, false).expect("map transfer code");
    memory::map_user_page_in_cr3(cr3, memory::USER_STACK_TOP - 4096, true).expect("map transfer stack");
    memory::write_user_region_in_cr3(cr3, memory::USER_ADDR_BASE, &code, code.len() as u64);

    process::set_preemption_enabled(false);
    let pid = process::create_user_process(
        "harden-ipc-xfer",
        memory::USER_ADDR_BASE,
        memory::USER_STACK_TOP,
        cr3,
        crate::gdt::GDT.1.user_code_selector.0,
        crate::gdt::GDT.1.user_data_selector.0,
    );
    let _ = process::with_cap_table(pid, |t| {
        t.push((ep_id, sender_ep_cap));
        t.push((attach_slot, mem_cap));
    });
    process::set_preemption_enabled(true);

    let status = process::waitpid(pid).expect("waitpid harden-ipc-xfer");
    assert_eq!(status, 0, "TransferMode::Transfer cap_table cleanup failed at step {}", status);

    // Drain the endpoint message and clean up the transferred capability + endpoint
    if let Ok(Some(msg)) = crate::ipc::raw_ipc_try_recv(ep_id, ep_cap) {
        if let Some(xfer_cap) = msg.capability {
            let _ = crate::cap::close(xfer_cap);
        }
    }
    crate::ipc::cleanup_unregistered_endpoint(ep_id, ep_cap);
    assert_eq!(memory::get_memory_stats().0, baseline, "IPC transfer test leaked frames");
    serial_println!("[REGRESSION] PASS Harden TransferMode::Transfer removes attach_slot from sender cap_table");
}

pub fn run() {
    test_caller_identity_and_dispatchers();
    test_sec_mem_page_end_cstr_and_negative_paths();
    test_smap_and_copy_user_helpers();
    test_fd_open_close_rights_and_stdio_reservation();
    test_cow_nx_and_map_user_phys_bounds();
    test_per_process_fd_isolation_and_lseek();
    test_abi_affinity_caperror_and_waitpid_encoding();
    test_socket_fd_base_and_close();
    test_sigkill_reclaims_frames_and_wakes_waitpid();
    test_sigcont_does_not_corrupt_blocked_process();
    test_sigaction_and_sigterm_ring3_delivery();
    test_net_frame_and_kill_waitpid_ring3_auth();
    test_service_attenuation_and_hijack_defense();
    test_ipc_transfer_removes_sender_cap_slot();
}
