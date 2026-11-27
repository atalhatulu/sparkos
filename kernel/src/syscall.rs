use crate::serial_println;
use crate::cap::Rights;
use crate::syscall_cap;

pub use spark_abi::syscall::*;
pub use spark_abi::errno::{
    EACCES_RET as EACCES, EAGAIN_RET as EAGAIN, EBADF_RET, EFAULT_RET as EFAULT,
    EINVAL_RET, EIO_RET, ENOENT_RET, ENOMEM_RET, ENOSYS_RET, ESRCH_RET,
};

pub fn init() {
    serial_println!("[OK] Syscall dispatcher initialized");
}



static FIRST_EXEC_PIDS: crate::sync::IrqMutex<alloc::vec::Vec<u64>> =
    crate::sync::IrqMutex::new(alloc::vec::Vec::new());

#[no_mangle]
pub extern "C" fn syscall_dispatcher(
    syscall_num: u64,
    arg1: u64,
    arg2: u64,
    arg3: u64,
    arg4: u64,
    arg5: u64,
) -> u64 {
    unsafe {
        core::arch::asm!("cld", options(nostack));
    }
    if crate::memory::smap_enabled() {
        unsafe {
            core::arch::asm!("clac", options(nostack));
        }
    }
    let pid = crate::task::process::current_pid();
    if pid > 0 {
        let mut executed = FIRST_EXEC_PIDS.lock();
        if executed.len() < 1024 && !executed.contains(&pid) {
            executed.push(pid);
            crate::serial_println!("[USER-EXEC] pid={} reached entrypoint", pid);
        }
    }
    if syscall_num != SYS_POLL_EVENT && syscall_num != SYS_YIELD {
        crate::serial_println!("[SYSCALL] pid={} num={} arg1={:#x}", pid, syscall_num, arg1);
    }

    // Preserve the original dispatcher structure; socket(net) syscalls use
    // arg1..arg3 only (the target IP is packed into a single u32 arg).
    let _ = (arg4, arg5);
    match syscall_num {
        SYS_EXIT => sys_exit(arg1),
        SYS_YIELD => sys_yield(),
        SYS_READ => {
            // Asama 2: fd reader yetkisi (Rights::READ). capability yoksa EACCES.
            if syscall_cap::check_fd_access(arg1 as u32, Rights(1)).is_err() {
                return EACCES;
            }
            crate::syscall_storage::sys_read(arg1, arg2, arg3)
        }
        SYS_OPEN => crate::syscall_storage::sys_open(arg1, arg2),
        SYS_CLOSE => {
            // Asama 2: fd destroy yetkisi (Rights::DESTROY=128), G1: close_fd.
            if syscall_cap::check_fd_access(arg1 as u32, Rights(128)).is_err() {
                return EACCES;
            }
            if arg1 >= crate::net_socket::SOCKET_FD_BASE as u64 {
                let _ = syscall_cap::remove_fd_from_current(arg1 as u32);
                return if crate::net_socket::close_socket_fd(arg1 as usize) {
                    0
                } else {
                    spark_abi::errno::EBADF_RET
                };
            }
            crate::syscall_storage::sys_close(arg1)
        }
        SYS_LSEEK => {
            // Asama 2: fd read-navigate yetkisi (Rights::READ).
            if syscall_cap::check_fd_access(arg1 as u32, Rights(1)).is_err() {
                return EACCES;
            }
            crate::syscall_storage::sys_lseek(arg1, arg2 as i64, arg3)
        }
        SYS_SOCKET => crate::net_socket::sys_socket(arg1, arg2),
        SYS_CONNECT | SYS_SEND | SYS_RECV => {
            // Asama 2: socket fd IO yetkisi (Rights::IO=8).
            if syscall_cap::check_fd_access(arg1 as u32, Rights(8)).is_err() {
                return EACCES;
            }
            match syscall_num {
                SYS_CONNECT => crate::net_socket::sys_connect(arg1, arg2, arg3),
                SYS_SEND => crate::net_socket::sys_send(arg1, arg2, arg3),
                SYS_RECV => crate::net_socket::sys_recv(arg1, arg2, arg3),
                _ => unreachable!(),
            }
        }
        SYS_FORK => {
            // Faz 3.6: SYS_FORK çekirdekten kaldırıldı (mikroçekirdekte fork yok,
            // spawn modeli esastır; POSIX uyumluluk servisi Faz 10'da MemObject ile taklit edecek).
            crate::serial_println!("[SYSCALL] SYS_FORK deprecated/removed -> ENOSYS");
            spark_abi::errno::ENOSYS_RET
        }
        SYS_EXEC => {
            // exec(elf_ptr, len): build a fresh user process from ELF bytes.
            serial_println!("[SYSCALL] SYS_EXEC ({:#x}, {}) from Ring 3", arg1, arg2);
            // Asama 2 (B3): EXECUTE yetkisi check.
            if syscall_cap::check_process_exec().is_err() {
                return EACCES;
            }
            // Asama 2.0 / 3: kernel adresini ve geçersiz kullanıcı tamponlarını engelle.
            let elf_bytes = match crate::sec_mem::copy_from_user_vec(
                arg1,
                arg2 as usize,
                crate::elf::MAX_IMAGE_BYTES,
            ) {
                Ok(b) => b,
                Err(_) => {
                    serial_println!("[SYSCALL] SYS_EXEC Error: invalid user buffer (EFAULT)");
                    return EFAULT;
                }
            };
            match crate::task::process::exec_elf_proc("execd", &elf_bytes) {
                Ok(pid) => pid,
                Err(e) => {
                    serial_println!("[SYSCALL] SYS_EXEC failed: {}", e);
                    EINVAL_RET
                }
            }
        }
        SYS_WAITPID => {
            // waitpid(target_pid): check if child process has exited
            let target_pid = arg1;
            let mut sched = crate::task::process::SCHEDULER.lock();
            if let Some(proc) = sched.get_process_mut(target_pid) {
                if pid > 0 && proc.parent_pid != Some(pid) {
                    return spark_abi::errno::EPERM_RET;
                }
                if proc.reaped {
                    return ENOENT_RET;
                }
                if proc.exited && proc.on_cpu.is_none() {
                    // Mask to 31 bits so bit 63 == 0 and exit status never collides
                    // with negative errno returns (-EAGAIN / -ENOENT).
                    let code = proc.exit_code & 0x7FFF_FFFF;
                    proc.reaped = true;
                    code
                } else {
                    // Not exited yet (or still finishing on CPU) -> return EAGAIN (-11)
                    EAGAIN
                }
            } else {
                // Process not found -> return -ENOENT (-2)
                ENOENT_RET
            }
        }
        SYS_WRITE => {
            // Asama 2: fd yazma yetkisi (Rights::WRITE=2). fd 1/2 stdio seed'li
            // oldugu icin gecer; fd>=3 icin backend yolu.
            if syscall_cap::check_fd_access(arg1 as u32, Rights(2)).is_err() {
                return EACCES;
            }
            // fd 1/2 (stdout/stderr) terminale, fd >= 3 dosyalara yazılır
            if arg1 == 1 || arg1 == 2 {
                sys_write(arg1, arg2, arg3)
            } else {
                crate::syscall_storage::sys_write(arg1, arg2, arg3)
            }
        }
        SYS_IPC_SEND => sys_ipc_send(arg1, arg2, arg3, arg4, arg5),
        SYS_IPC_RECV => sys_ipc_recv(arg1, arg2, arg3, arg4, arg5),
        SYS_IPC_TRY_RECV => sys_ipc_try_recv(arg1, arg2, arg3, arg4, arg5),
        SYS_IOPERM => sys_ioperm(arg1, arg2, arg3),
        // Aşama 5.2: user-space servis çerçevesi. Her ikisi de process modeli
        // altında çalışmalı — kernel executor içinden çağrılırsa EACCES.
        SYS_IPC_CREATE_ENDPOINT => sys_ipc_create_endpoint(arg1),
        SYS_IPC_BIND_IRQ => sys_ipc_bind_irq(arg1, arg2, arg3),
        SYS_MAP_DMA => sys_map_dma(arg1, arg2, arg3),
        SYS_NET_SEND_FRAME => sys_net_send_frame(arg1, arg2),
        SYS_NET_RECV_FRAME => sys_net_recv_frame(arg1, arg2),
        SYS_IPC_CANCEL => sys_ipc_cancel(arg1),
        SYS_IPC_CREATE_SLOT => sys_ipc_create_slot(arg1, arg2, arg3),
        #[cfg(feature = "legacy-desktop")]
        SYS_CREATE_SURFACE => {
            match crate::surface::create_surface(arg1 as u32, arg2 as u32) {
                Ok(id) => id,
                Err(_) => ENOMEM_RET,
            }
        }
        #[cfg(feature = "legacy-desktop")]
        SYS_PRESENT_SURFACE => {
            let x = ((arg2 >> 48) & 0xFFFF) as u32;
            let y = ((arg2 >> 32) & 0xFFFF) as u32;
            let w = ((arg2 >> 16) & 0xFFFF) as u32;
            let h = (arg2 & 0xFFFF) as u32;
            match crate::surface::present_surface(arg1, x, y, w, h) {
                Ok(_) => 0,
                Err(_) => EINVAL_RET,
            }
        }
        #[cfg(feature = "legacy-desktop")]
        SYS_DESTROY_SURFACE => {
            match crate::surface::destroy_surface(arg1) {
                Ok(_) => 0,
                Err(_) => EINVAL_RET,
            }
        }
        #[cfg(feature = "legacy-desktop")]
        SYS_CREATE_WINDOW => {
            let pid = crate::task::process::current_pid();
            match crate::wm::WM.lock().create_window(pid, arg1, arg2 as i32, arg3 as i32, arg4 as u32, arg5 as u32) {
                Ok(id) => id,
                Err(_) => ENOMEM_RET,
            }
        }
        #[cfg(feature = "legacy-desktop")]
        SYS_DESTROY_WINDOW => {
            let pid = crate::task::process::current_pid();
            let res = crate::wm::WM.lock().destroy_window(pid, arg1);
            match res {
                Ok(_) => {
                    let is_exited = crate::task::process::SCHEDULER.lock().is_exited(pid);
                    if is_exited {
                        crate::task::process::exit_current();
                    }
                    0
                }
                Err(_) => EINVAL_RET,
            }
        }
        #[cfg(feature = "legacy-desktop")]
        SYS_MOVE_WINDOW => {
            let pid = crate::task::process::current_pid();
            match crate::wm::WM.lock().move_window(pid, arg1, arg2 as i32, arg3 as i32) {
                Ok(_) => 0,
                Err(_) => EINVAL_RET,
            }
        }
        #[cfg(feature = "legacy-desktop")]
        SYS_MINIMIZE_WINDOW => {
            let pid = crate::task::process::current_pid();
            match crate::wm::WM.lock().minimize_window(pid, arg1) {
                Ok(_) => 0,
                Err(_) => EINVAL_RET,
            }
        }
        #[cfg(feature = "legacy-desktop")]
        SYS_RESTORE_WINDOW => {
            let pid = crate::task::process::current_pid();
            match crate::wm::WM.lock().restore_window(pid, arg1) {
                Ok(_) => 0,
                Err(_) => EINVAL_RET,
            }
        }
        #[cfg(feature = "legacy-desktop")]
        SYS_POLL_EVENT => {
            let pid = crate::task::process::current_pid();
            let ev_size = core::mem::size_of::<crate::input::InputEvent>();
            if crate::sec_mem::check_user_write_range(arg1, ev_size).is_err() {
                return EFAULT;
            }
            if let Some(ev) = crate::input::INPUT_QUEUES.lock().get_mut(&pid).and_then(|q| q.pop()) {
                let ev_bytes = unsafe {
                    core::slice::from_raw_parts(&ev as *const _ as *const u8, ev_size)
                };
                if crate::sec_mem::copy_to_user(arg1, ev_bytes).is_ok() {
                    1
                } else {
                    EFAULT
                }
            } else {
                0
            }
        }
        #[cfg(not(feature = "legacy-desktop"))]
        SYS_CREATE_SURFACE | SYS_PRESENT_SURFACE | SYS_DESTROY_SURFACE |
        SYS_CREATE_WINDOW | SYS_DESTROY_WINDOW | SYS_MOVE_WINDOW |
        SYS_MINIMIZE_WINDOW | SYS_RESTORE_WINDOW | SYS_POLL_EVENT => {
            // TODO(Faz5): desktop & surface syscalls routed to user-space compositor service
            ENOSYS_RET
        }
        SYS_SETAFFINITY => {
            let pid = if arg1 == 0 { crate::task::process::current_pid() } else { arg1 };
            let target_cpu = if arg2 == spark_abi::errno::AFFINITY_ANY || arg2 == u64::MAX {
                None
            } else {
                match usize::try_from(arg2) {
                    Ok(cpu) => Some(cpu),
                    Err(_) => return EINVAL_RET,
                }
            };
            match crate::task::process::set_process_cpu_affinity(pid, target_cpu) {
                Ok(_) => 0,
                Err("Process not found") => ESRCH_RET,
                Err(_) => EINVAL_RET,
            }
        }
        SYS_GETAFFINITY => {
            let pid = if arg1 == 0 { crate::task::process::current_pid() } else { arg1 };
            match crate::task::process::get_process_cpu_affinity(pid) {
                Some(Some(cpu)) => cpu as u64,
                Some(None) => spark_abi::errno::AFFINITY_ANY,
                None => ESRCH_RET,
            }
        }
        SYS_MKDIR => crate::syscall_storage::sys_mkdir(arg1),
        SYS_STAT => crate::syscall_storage::sys_stat(arg1, arg2),
        SYS_KILL => {
            let authorized = if pid == 0 || arg1 == pid {
                true
            } else {
                let is_parent = {
                    let sched = crate::task::process::SCHEDULER.lock();
                    sched.get_process(arg1).and_then(|p| p.parent_pid) == Some(pid)
                };
                is_parent || crate::task::process::with_cap_table(pid, |t| {
                    t.iter().any(|(_, h)| {
                        crate::cap::object_identity(*h)
                            .ok()
                            .map(|(k, _)| k == crate::cap::ObjectKind::Process)
                            .unwrap_or(false)
                            && crate::cap::check_rights(*h, Rights::DESTROY).is_ok()
                    })
                })
                .unwrap_or(false)
            };
            if !authorized {
                return spark_abi::errno::EPERM_RET;
            }
            match crate::task::process::send_signal(arg1, arg2 as u32) {
                Ok(_) => 0,
                Err(_) => ESRCH_RET,
            }
        }
        SYS_SIGACTION => {
            if arg2 != 0 && arg2 >= crate::memory::USER_ADDR_LIMIT {
                return EINVAL_RET;
            }
            match crate::task::process::register_signal_handler(arg1 as u32, arg2) {
                Ok(_) => 0,
                Err(_) => EINVAL_RET,
            }
        }
        SYS_SIGPROCMASK => {
            match crate::task::process::set_signal_mask(arg1 as u32, arg2 as u32) {
                Ok(old_mask) => old_mask as u64,
                Err(_) => EINVAL_RET,
            }
        }
        _ => {
            serial_println!("[SYSCALL] Unknown syscall number: {}", syscall_num);
            ENOSYS_RET
        }
    }
}

/// Maximum payload size accepted per IPC send / console write syscall (64 KiB).
const MAX_SYSCALL_COPY_LEN: usize = 64 * 1024;

fn sys_ipc_send(ep_id: u64, buf_ptr: u64, len: u64, attach_slot: u64, mode_val: u64) -> u64 {
    let pid = crate::task::process::current_pid();
    let sender_cap = match crate::task::process::with_cap_table(pid, |t| {
        crate::syscall_cap::find_fd_in_table(t, ep_id as u32)
    }) {
        Some(Some(h)) => h,
        _ => return EACCES,
    };

    let data = match crate::sec_mem::copy_from_user_vec(buf_ptr, len as usize, MAX_SYSCALL_COPY_LEN) {
        Ok(d) => d,
        Err(_) => return EFAULT,
    };

    let attached_cap = if attach_slot != 0 {
        crate::task::process::with_cap_table(pid, |t| {
            crate::syscall_cap::find_fd_in_table(t, attach_slot as u32)
        }).flatten()
    } else {
        None
    };

    let mode = match mode_val {
        1 => crate::ipc::TransferMode::Transfer,
        2 => crate::ipc::TransferMode::Lend,
        _ => crate::ipc::TransferMode::None,
    };

    match crate::ipc::raw_ipc_send(ep_id as u32, sender_cap, &data, attached_cap, mode) {
        Ok(_) => {
            if matches!(mode, crate::ipc::TransferMode::Transfer) {
                if let Some(cap) = attached_cap {
                    crate::task::process::with_cap_table(pid, |t| {
                        crate::syscall_cap::remove_entry_from_table(t, attach_slot as u32, cap);
                    });
                }
            }
            0
        }
        Err(e) => e.to_errno_ret(),
    }
}

/// Alınan IPC mesajını kullanıcı tamponuna kopyalar;
/// - Payload her zaman kullanıcı tamponuna kopyalanır ve kopyalanan bayt sayısı (payload len) döndürülür.
/// - Capability durumu ayrık olarak raporlanır (CAP_INV-7/11, Görev B):
///   - Meşru (valid) ve `out_cap_ptr != 0` ise: alıcı sürecin `cap_table`'ında boş bir FD (>= 1000)
///     ayrılır, `(fd, cap)` kaydedilir ve `out_cap_ptr`'ye `(fd, generation)` (8 bayt LE) yazılır;
///     `out_status_ptr`'ye 0 (OK) yazılır. Böylece alıcı `fd` ile `sys_close`/`sys_map_dma`/`sys_ipc_send`
///     çağırabilir ve süreç çıkışında `destroy_process_cspace` slotu geri kazanır.
///   - Meşru (valid) ve `out_cap_ptr == 0` ise: `TransferMode::Transfer` ile üretilen yeni handle
///     kapatılır (`MAX_CAP_SLOTS` sızıntısı önlenir); `out_status_ptr`'ye 0 yazılır.
///   - Mesaj kuyruktayken revoke edilmişse: `out_cap_ptr`'ye 0 yazılır; `out_status_ptr`'ye 1 (CAP_REVOKED) yazılır.
///     SESSİZ DROP YOKTUR: Revoke edilmiş capability taşıyan mesajda dahi payload veri kaybı olmadan teslim edilir.
///   - Geçersiz (invalid) ise: `out_cap_ptr`'ye 0 yazılır; `out_status_ptr`'ye 2 (CAP_INVALID) yazılır.
///   - Capability yoksa: `out_status_ptr`'ye 0 yazılır.
fn copy_ipc_msg_to_user(
    msg: crate::ipc::CapMessage<alloc::vec::Vec<u8>>,
    buf_ptr: u64,
    out_cap_ptr: u64,
    out_status_ptr: u64,
    max_len: u64,
) -> u64 {
    let is_transfer = msg.transfer_mode == crate::ipc::TransferMode::Transfer;
    let close_transferred_cap = |cap_opt: Option<crate::cap::CapHandle>| {
        if is_transfer {
            if let Some(cap) = cap_opt {
                let _ = crate::cap::close(cap);
            }
        }
    };

    if (out_cap_ptr != 0 && crate::sec_mem::check_user_write_range(out_cap_ptr, 8).is_err())
        || (out_status_ptr != 0 && crate::sec_mem::check_user_write_range(out_status_ptr, 4).is_err())
    {
        close_transferred_cap(msg.capability);
        return EFAULT;
    }

    let n = core::cmp::min(msg.payload.len(), max_len as usize);
    if crate::sec_mem::copy_to_user(buf_ptr, &msg.payload[..n]).is_err() {
        close_transferred_cap(msg.capability);
        return EFAULT;
    }

    let mut cap_status: u32 = 0; // 0 = OK / No cap, 1 = CAP_REVOKED, 2 = CAP_INVALID
    let mut cap_bytes_opt: Option<[u8; 8]> = None;
    let mut registered_fd: Option<(u64, u32, crate::cap::CapHandle)> = None;

    if let Some(cap) = msg.capability {
        match crate::cap::check_rights(cap, crate::cap::Rights::empty()) {
            Ok(_) => {
                if out_cap_ptr != 0 {
                    let pid = crate::task::process::current_pid();
                    let fd_opt = crate::task::process::with_cap_table(pid, |t| {
                        crate::syscall_cap::alloc_and_insert_cap_in_table(t, cap, 1000)
                    })
                    .flatten();

                    match fd_opt {
                        Some(fd) => {
                            registered_fd = Some((pid, fd, cap));
                            let mut bytes = [0u8; 8];
                            bytes[..4].copy_from_slice(&fd.to_le_bytes());
                            bytes[4..8].copy_from_slice(&cap.generation.to_le_bytes());
                            cap_bytes_opt = Some(bytes);
                            cap_status = 0;
                        }
                        None => {
                            close_transferred_cap(Some(cap));
                            return EACCES;
                        }
                    }
                } else {
                    close_transferred_cap(Some(cap));
                    cap_status = 0;
                }
            }
            Err(crate::cap::CapError::Revoked) => {
                close_transferred_cap(Some(cap));
                cap_bytes_opt = Some([0u8; 8]);
                cap_status = 1; // CAP_REVOKED
            }
            Err(_) => {
                close_transferred_cap(Some(cap));
                cap_bytes_opt = Some([0u8; 8]);
                cap_status = 2; // CAP_INVALID
            }
        }
    }

    let rollback_cap = |reg: Option<(u64, u32, crate::cap::CapHandle)>| {
        if let Some((pid, fd, cap)) = reg {
            let _ = crate::task::process::with_cap_table(pid, |t| {
                crate::syscall_cap::remove_entry_from_table(t, fd, cap)
            });
            if is_transfer {
                let _ = crate::cap::close(cap);
            }
        }
    };

    if out_cap_ptr != 0 {
        if let Some(ref cap_bytes) = cap_bytes_opt {
            if crate::sec_mem::copy_to_user(out_cap_ptr, cap_bytes).is_err() {
                rollback_cap(registered_fd);
                return EFAULT;
            }
        }
    }

    if out_status_ptr != 0 {
        if crate::sec_mem::copy_to_user(out_status_ptr, &cap_status.to_le_bytes()).is_err() {
            rollback_cap(registered_fd);
            return EFAULT;
        }
    }

    n as u64
}

fn sys_ipc_recv(ep_id: u64, buf_ptr: u64, max_len: u64, out_cap_ptr: u64, out_status_ptr: u64) -> u64 {
    // Aşama 5.1: interrupt context'te birikmiş IRQ olaylarını (interrupt dışı) boşalt.
    // Aksi halde servis recv döngüsü bağlı olayları IRQ'lar arasında göremezdi.
    crate::ipc::deliver_pending_irqs();

    let pid = crate::task::process::current_pid();
    let receiver_cap = match crate::task::process::with_cap_table(pid, |t| {
        crate::syscall_cap::find_fd_in_table(t, ep_id as u32)
    }) {
        Some(Some(h)) => h,
        _ => return EACCES,
    };

    if crate::sec_mem::check_user_write_range(buf_ptr, max_len as usize).is_err() {
        return EFAULT;
    }

    match crate::ipc::raw_ipc_recv(ep_id as u32, receiver_cap) {
        Ok(msg) => copy_ipc_msg_to_user(msg, buf_ptr, out_cap_ptr, out_status_ptr, max_len),
        Err(e) => e.to_errno_ret(),
    }
}

/// Non-blocking IPC alımı. Kuyruk boşsa EAGAIN döner (CPU kilitlemez, bekletmez).
/// User-space servisler bunu poll edip SYS_YIELD ile zaman dilimlerini verir.
fn sys_ipc_try_recv(ep_id: u64, buf_ptr: u64, max_len: u64, out_cap_ptr: u64, out_status_ptr: u64) -> u64 {
    // Aşama 5.1: recv öncesi birikmiş IRQ olaylarını boşalt — try_recv poll döngüsü
    // (Aşama 5.2 keysvc) her iterasyonda buraya gelir, olayı hemen görür.
    crate::ipc::deliver_pending_irqs();

    let pid = crate::task::process::current_pid();
    let receiver_cap = match crate::task::process::with_cap_table(pid, |t| {
        crate::syscall_cap::find_fd_in_table(t, ep_id as u32)
    }) {
        Some(Some(h)) => h,
        _ => return EACCES,
    };

    if crate::sec_mem::check_user_write_range(buf_ptr, max_len as usize).is_err() {
        return EFAULT;
    }

    match crate::ipc::raw_ipc_try_recv(ep_id as u32, receiver_cap) {
        Ok(Some(msg)) => copy_ipc_msg_to_user(msg, buf_ptr, out_cap_ptr, out_status_ptr, max_len),
        Ok(None) => EAGAIN,
        Err(e) => e.to_errno_ret(),
    }
}

/// Aşama 5.2: servis adres alanında yeni bir IPC endpoint oluşturur. Return değeri
/// (ep_id) aynı zamanda servisin cap_table'ındaki fd'dir — bu kısıt ipc.rs'in
/// "ep_id == cap_table fd" aramasıyla birlikte çalışmak için zorunludur.
///
/// Gate'ler:
/// - process modeli altında çalışmalı (kernel executor'dan çağrılamaz) → EACCES
/// - cap_table'da ep_id çakışması varsa oluşturma reddedilir → EACCES
fn sys_ipc_create_endpoint(capacity: u64) -> u64 {
    if !crate::task::process::current_is_user_process() {
        serial_println!("[SYSCALL] SYS_IPC_CREATE_ENDPOINT EACCES: not a user process");
        return EACCES;
    }

    // SEC-12: Bounded capacity validation to prevent Kernel Heap OOM DoS
    if capacity == 0 || capacity > crate::ipc::MAX_ENDPOINT_CAPACITY as u64 {
        serial_println!("[SYSCALL] SYS_IPC_CREATE_ENDPOINT EINVAL: capacity {} out of bounds (1..{})",
            capacity, crate::ipc::MAX_ENDPOINT_CAPACITY);
        return (-22i64) as u64; // -EINVAL
    }

    let pid = crate::task::process::current_pid();

    let (ep_id, ep_root) = match crate::ipc::create_raw_endpoint(capacity as usize) {
        Ok(pair) => pair,
        Err(e) => {
            serial_println!("[SYSCALL] SYS_IPC_CREATE_ENDPOINT failed: {:?}", e);
            return e.to_errno_ret();
        }
    };
    serial_println!("[SYSCALL] pid {} created endpoint {}", pid, ep_id);

    // Root handle'ı ep_id fd'sine yerleştir. create_raw_endpoint cap_table'dan
    // bağımsız üretir (ep_id, monotonic NEXT_EP_ID ad alanından gelir, capability
    // object store'un handle.slot'undan değil); bu adım handle'ı tabloya ekler ve
    // böylece ipc.rs'in `ep_id == cap_table fd` araması (sys_ipc_try_recv vb.)
    // çağıran servis için de çalışır.
    let inserted = crate::task::process::with_cap_table(pid, |t| {
        // Çakışma koruması: aynı ep_id fd'si zaten doluysa üzerine yazma, reddet.
        if crate::syscall_cap::find_fd_in_table(t, ep_id).is_some() {
            return false;
        }
        t.push((ep_id, ep_root));
        true
    });

    if inserted == Some(true) {
        crate::ipc::register_endpoint_owner(ep_id, pid as u32);
        ep_id as u64
    } else {
        crate::ipc::cleanup_unregistered_endpoint(ep_id, ep_root);
        serial_println!("[SYSCALL] SYS_IPC_CREATE_ENDPOINT EACCES: fd {} already taken", ep_id);
        EACCES
    }
}

/// Aşama 5.2: servis, elindeki Device capability ile bir IRQ'yu kendi endpoint'ine
/// bağlar. Gate'ler (confused deputy koruması):
/// - process modeli altında çalışmalı → EACCES
/// - device_fd, Device tipinde bir handle'a MANAGE hakkıyla karşılık gelmeli
/// - ep_id, çağıranın cap_table'ında WRITE hakkıyla bulunmalı
/// - IRQ numarası 0..=15 aralığında olmalı (PIC)
fn sys_ipc_bind_irq(device_fd: u64, irq: u64, ep_id: u64) -> u64 {
    if !crate::task::process::current_is_user_process() {
        serial_println!("[SYSCALL] SYS_IPC_BIND_IRQ EACCES: not a user process");
        return EACCES;
    }
    if irq > 15 {
        serial_println!("[SYSCALL] SYS_IPC_BIND_IRQ EACCES: irq {} out of PIC range", irq);
        return EACCES;
    }
    let pid = crate::task::process::current_pid();

    let device_cap = match crate::task::process::with_cap_table(pid, |t| {
        crate::syscall_cap::find_fd_in_table(t, device_fd as u32)
    }) {
        Some(Some(h)) => h,
        _ => return EACCES,
    };
    let writer_cap = match crate::task::process::with_cap_table(pid, |t| {
        crate::syscall_cap::find_fd_in_table(t, ep_id as u32)
    }) {
        Some(Some(h)) => h,
        _ => return EACCES,
    };

    match crate::ipc::bind_irq(device_cap, irq as u8, ep_id as u32, writer_cap) {
        Ok(()) => {
            serial_println!("[SYSCALL] pid {} bound irq {} -> ep {}", pid, irq, ep_id);
            0
        }
        Err(e) => {
            serial_println!("[SYSCALL] SYS_IPC_BIND_IRQ failed: {:?}", e);
            e.to_errno_ret()
        }
    }
}

fn sys_ioperm(start_port: u64, end_port: u64, enable: u64) -> u64 {
    let pid = crate::task::process::current_pid();

    if start_port > end_port || end_port > 65535 {
        return EINVAL_RET;
    }

    // Per-device gate (Asama 4): process'in cap_table'ında ObjectKind::Device tipinde
    // bir capability olmalı VE istenen aralık o cihaza bağlı aralığın alt kümesi olmalı.
    // Socket fd'lerinin Rights::IO=8 taşıması nedeniyle eski boolean gate (`.any(.. |
    // check_rights(*h, Rights(8)).is_ok())`) bir ayrıcalık yükseltme açığıydı: ağ
    // erişimli bir process hiçbir cihaz bağlamadan TÜM portlara erişebiliyordu.
    let device_cap = match crate::task::process::with_cap_table(pid, |t| {
        t.iter()
            .map(|(_, h)| *h)
            .find(|h| crate::cap::object_identity(*h).ok().map(|(k, _)| k == crate::cap::ObjectKind::Device).unwrap_or(false))
    }) {
        Some(Some(h)) => h,
        _ => {
            serial_println!("[SYSCALL] sys_ioperm EACCES: pid {} has no device capability", pid);
            return EACCES;
        }
    };

    if let Err(e) = crate::cap::port_range_allowed(device_cap, start_port as u16, end_port as u16) {
        serial_println!("[SYSCALL] sys_ioperm {:?}: pid {} ports {:#x}..={:#x} outside bound device range", e, pid, start_port, end_port);
        return e.to_errno_ret();
    }

    let cpu_id = crate::smp::current_cpu_id();
    if enable != 0 {
        let ports = Some((start_port as u16, end_port as u16));
        crate::task::process::set_current_allowed_ports(ports);
        crate::task::process::sync_iopb_for_process_for_cpu(cpu_id, ports);
        serial_println!("[SYSCALL] sys_ioperm: enabled ports {:#x}..={:#x} for pid {} on cpu {}", start_port, end_port, pid, cpu_id);
    } else {
        crate::task::process::set_current_allowed_ports(None);
        crate::task::process::sync_iopb_for_process_for_cpu(cpu_id, None);
        serial_println!("[SYSCALL] sys_ioperm: disabled ports {:#x}..={:#x} for pid {} on cpu {}", start_port, end_port, pid, cpu_id);
    }

    0
}

fn sys_exit(status: u64) -> u64 {
    serial_println!("[SYSCALL] sys_exit({}) called from Ring 3", status);
    // Process-model path: terminate this process via the scheduler and switch
    // to the next ready process (never returns). Uses the per-PCB kernel
    // state, not the legacy KERNEL_RSP/KERNEL_RIP globals.
    if crate::task::process::current_is_user_process() {
        if let Some((pid, name)) = crate::task::process::current_process_info() {
            serial_println!("[PROC] pid {} ('{}') exiting with status {}", pid, name, status);
            if let Some(proc) = crate::task::process::SCHEDULER.lock().get_process_mut(pid) {
                proc.exit_code = status;
            }
        }
        crate::task::process::exit_current();
    }
    // Legacy single-app path (shell.rs exec_elf): the process model is not
    // active, so return to the kernel at the saved global resume point.
    unsafe {
        core::arch::asm!(
            "cli",
            "mov rsp, {kernel_rsp}",
            "jmp {kernel_rip}",
            kernel_rsp = in(reg) crate::user::KERNEL_RSP,
            kernel_rip = in(reg) crate::user::KERNEL_RIP,
            options(noreturn)
        );
    }
}

/// Cooperative yield: yields remaining quantum and triggers round-robin schedule.
fn sys_yield() -> u64 {
    if crate::task::process::preemption_enabled() {
        crate::task::process::schedule();
    }
    0
}

fn sys_write(fd: u64, buf_ptr: u64, len: u64) -> u64 {
    if fd == 1 || fd == 2 { // stdout or stderr
        let len_usize = len as usize;
        let bytes = match crate::sec_mem::copy_from_user_vec(buf_ptr, len_usize, MAX_SYSCALL_COPY_LEN) {
            Ok(b) => b,
            Err(_) => {
                serial_println!("[SYSCALL] sys_write Error: invalid user buffer (EFAULT)");
                return EFAULT;
            }
        };
        if let Ok(s) = core::str::from_utf8(&bytes) {
            let mut w = x86_64::instructions::interrupts::without_interrupts(|| crate::vga_buffer::WRITE_LOCK.lock());
            let color = if fd == 1 { crate::vga_buffer::Color::LightGreen } else { crate::vga_buffer::Color::LightRed };
            w.set_color(color, crate::vga_buffer::Color::Black);
            core::fmt::Write::write_str(&mut *w, s).unwrap();
            w.set_color(crate::vga_buffer::Color::White, crate::vga_buffer::Color::Black);
            crate::serial_println!("[USER PRINT (fd {})]: {}", fd, s);
            return len;
        } else {
            crate::serial_println!("[SYSCALL] sys_write Error: Invalid UTF-8");
            return EINVAL_RET;
        }
    }
    
    crate::serial_println!("[SYSCALL] sys_write Error: Unsupported fd {}", fd);
    EBADF_RET
}

/// Aşama 6.2: Capability-Gated DMA bölgesi eşleme köprüsü.
/// Sürücü süreci kendi Ring-3 adres alanına tahsisli DMA bölgesini eşler.
fn sys_map_dma(dma_slot: u64, virt_addr: u64, pages: u64) -> u64 {
    if !crate::task::process::current_is_user_process() {
        serial_println!("[SYSCALL] SYS_MAP_DMA EACCES: not a user process");
        return EACCES;
    }
    let pid = crate::task::process::current_pid();

    let total_bytes = match (pages as usize).checked_mul(4096) {
        Some(b) => b,
        None => return EFAULT,
    };

    if !crate::memory::is_user_range(virt_addr, total_bytes) {
        serial_println!("[SYSCALL] SYS_MAP_DMA EFAULT: virt_addr 0x{:x} outside user space", virt_addr);
        return EFAULT;
    }

    if !crate::dma_region::is_page_aligned(virt_addr) {
        serial_println!("[SYSCALL] SYS_MAP_DMA EFAULT: virt_addr 0x{:x} not page aligned", virt_addr);
        return EFAULT;
    }

    let cap_handle = match crate::task::process::with_cap_table(pid, |t| {
        crate::syscall_cap::find_fd_in_table(t, dma_slot as u32)
    }) {
        Some(Some(h)) => h,
        _ => return EACCES,
    };

    // Rights::MAP(4) | Rights::DMA(16) kontrolü
    if let Err(e) = crate::cap::check_rights(cap_handle, crate::cap::Rights(4 | 16)) {
        serial_println!("[SYSCALL] SYS_MAP_DMA {:?}: missing MAP|DMA rights", e);
        return e.to_errno_ret();
    }

    let (phys_addr, max_pages) = match crate::dma_region::lookup_dma_region(cap_handle.slot) {
        Some(pair) => pair,
        None => {
            serial_println!("[SYSCALL] SYS_MAP_DMA EACCES: no registered DMA region for cap slot {}", cap_handle.slot);
            return EACCES;
        }
    };

    if pages > max_pages {
        serial_println!("[SYSCALL] SYS_MAP_DMA EFAULT: requested {} pages exceeds region capacity {}", pages, max_pages);
        return EFAULT;
    }

    match crate::memory::map_user_phys_range(virt_addr, x86_64::PhysAddr::new(phys_addr), pages, true) {
        Ok(_) => {
            serial_println!("[SYSCALL] SYS_MAP_DMA: mapped {} pages at virt 0x{:x} -> phys 0x{:x} for pid {}",
                pages, virt_addr, phys_addr, pid);
            0
        }
        Err(e) => {
            serial_println!("[SYSCALL] SYS_MAP_DMA failed: {}", e);
            EFAULT
        }
    }
}

/// Aşama 6.3: DmaSlot Buffer-Cap Oluşturma Köprüsü.
///
/// netdrv (Ring 3), elindeki DMA bölgesi capability'siyle (`dma_fd`) bölge
/// içindeki bir alt-aralığı (ör. RX ring'de gelen frame) üst yığına zero-copy
/// ulaştırmak için yeni bir `ObjectKind::Memory` slot cap üretir. Slot, SLOT_MAP
/// kaydına bölgenin fiziksel adresi + `offset`/`len` olarak bağlanır; üst yığın
/// `dma_region::resolve_slot_cap` ile aynı fiziksel sayfaların kernel-görünür
/// sanal adresini alır — veri hiç kopyalanmaz.
///
/// Gate'ler (sys_map_dma ile aynı kalıp):
/// - process modeli altında çalışmalı → EACCES
/// - `dma_fd` tabloda bulunmalı → EACCES
/// - handle MAP(4)|DMA(16) hakkı taşımalı → EACCES
/// - handle kayıtlı bir DMA bölgesine işaret etmeli → EACCES
/// - `len==0` veya `offset+len` bölge kapasitesini aşmalı → EFAULT
///
/// Return: yeni slot cap'inin fd'si (>= 1000).
fn sys_ipc_create_slot(dma_fd: u64, offset: u64, len: u64) -> u64 {
    if !crate::task::process::current_is_user_process() {
        serial_println!("[SYSCALL] SYS_IPC_CREATE_SLOT EACCES: not a user process");
        return EACCES;
    }
    let pid = crate::task::process::current_pid();

    let dma_cap = match crate::task::process::with_cap_table(pid, |t| {
        crate::syscall_cap::find_fd_in_table(t, dma_fd as u32)
    }) {
        Some(Some(h)) => h,
        _ => return EACCES,
    };

    // Rights::MAP(4) | Rights::DMA(16) kontrolü
    if let Err(e) = crate::cap::check_rights(dma_cap, crate::cap::Rights(4 | 16)) {
        serial_println!("[SYSCALL] SYS_IPC_CREATE_SLOT {:?}: missing MAP|DMA rights", e);
        return e.to_errno_ret();
    }

    let (region_phys, pages) = match crate::dma_region::lookup_dma_region(dma_cap.slot) {
        Some(pair) => pair,
        None => {
            serial_println!("[SYSCALL] SYS_IPC_CREATE_SLOT EACCES: no registered DMA region for cap slot {}", dma_cap.slot);
            return EACCES;
        }
    };

    let offset_usize = offset as usize;
    let len_usize = len as usize;
    let region_bytes = (pages as usize) * 4096;
    if len_usize == 0 || offset_usize.checked_add(len_usize).map_or(true, |end| end > region_bytes) {
        serial_println!("[SYSCALL] SYS_IPC_CREATE_SLOT EFAULT: slot range out of DMA region bounds");
        return EFAULT;
    }

    // Yeni slot cap: bağımsız Memory object (lineage'dan ayrı yaşar).
    let slot_cap = match crate::cap::create_object(crate::cap::ObjectKind::Memory) {
        Ok(h) => h,
        Err(e) => {
            serial_println!("[SYSCALL] SYS_IPC_CREATE_SLOT failed: capability store exhausted ({:?})", e);
            return e.to_errno_ret();
        }
    };
    let (kind, object_idx) = match crate::cap::object_identity(slot_cap) {
        Ok(pair) => pair,
        Err(e) => {
            serial_println!("[SYSCALL] SYS_IPC_CREATE_SLOT failed: object_identity {:?}", e);
            return e.to_errno_ret();
        }
    };
    debug_assert_eq!(kind, crate::cap::ObjectKind::Memory);
    crate::dma_region::register_slot(object_idx, region_phys, offset_usize, len_usize);

    // Boş fd'yi 1000'den itibaren tara; cap_table'a ekle ve fd'yi döndür.
    let fd = match crate::task::process::with_cap_table(pid, |t| {
        let mut fd = 1000u32;
        while t.iter().any(|(f, _)| *f == fd) {
            fd += 1;
        }
        t.push((fd, slot_cap));
        fd
    }) {
        Some(fd) => fd,
        None => {
            serial_println!("[SYSCALL] SYS_IPC_CREATE_SLOT EACCES: process table vanished");
            return EACCES;
        }
    };

    serial_println!("[SYSCALL] pid {} created slot cap fd {} (phys 0x{:x}+{} len {})",
        pid, fd, region_phys, offset_usize, len_usize);
    fd as u64
}

/// Maximum raw Ethernet frame length accepted by `sys_net_send_frame`.
const MAX_NET_FRAME_LEN: usize = 8192;

fn current_has_device_io_cap() -> bool {
    let pid = crate::task::process::current_pid();
    crate::task::process::with_cap_table(pid, |t| {
        t.iter().any(|(_, h)| {
            crate::cap::object_identity(*h)
                .ok()
                .map(|(k, _)| k == crate::cap::ObjectKind::Device)
                .unwrap_or(false)
                && crate::cap::check_rights(*h, Rights::IO).is_ok()
        })
    })
    .unwrap_or(false)
}

/// Aşama 6.3: Zero-Copy L2 Frame Gönderim Köprüsü.
#[allow(static_mut_refs)]
fn sys_net_send_frame(buf_ptr: u64, len: u64) -> u64 {
    if !crate::task::process::current_is_user_process() || !current_has_device_io_cap() {
        return EACCES;
    }
    let bytes = match crate::sec_mem::copy_from_user_vec(buf_ptr, len as usize, MAX_NET_FRAME_LEN) {
        Ok(b) => b,
        Err(_) => return EFAULT,
    };
    if crate::rtl8139::send_packet(&bytes) {
        return len;
    }
    EACCES
}

/// Aşama 6.3: Zero-Copy / Direct L2 Frame Alım Köprüsü.
fn sys_net_recv_frame(buf_ptr: u64, max_len: u64) -> u64 {
    if !crate::task::process::current_is_user_process() || !current_has_device_io_cap() {
        return EACCES;
    }
    if crate::sec_mem::check_user_write_range(buf_ptr, max_len as usize).is_err() {
        return EFAULT;
    }
    if let Some(packet) = crate::rtl8139::poll_rx() {
        let copy_len = packet.len().min(max_len as usize);
        if crate::sec_mem::copy_to_user(buf_ptr, &packet[..copy_len]).is_err() {
            return EFAULT;
        }
        return copy_len as u64;
    }
    EAGAIN
}

/// Aşama 7.1: Cooperative IPC İptal Köprüsü.
fn sys_ipc_cancel(ep_id: u64) -> u64 {
    let pid = crate::task::process::current_pid();
    let cap_handle = match crate::task::process::with_cap_table(pid, |t| {
        crate::syscall_cap::find_fd_in_table(t, ep_id as u32)
    }) {
        Some(Some(h)) => h,
        _ => return EACCES,
    };

    if let Err(e) = crate::cap::check_rights(cap_handle, crate::cap::Rights(1 | 2)) {
        return e.to_errno_ret();
    }

    match crate::ipc::cancel_endpoint(ep_id as u32, cap_handle) {
        Ok(canceled_count) => {
            serial_println!("[SYSCALL] sys_ipc_cancel: canceled {} in-flight messages on ep {}", canceled_count, ep_id);
            0
        }
        Err(e) => e.to_errno_ret(),
    }
}
