//! POSIX signal constants, signal delivery, handler registration, and signal masking.

use super::wait_queue::BlockReason;
use super::{current_pid, ProcessState, SCHEDULER};

// ---------------------------------------------------------------------------
// POSIX Signal Constants
// ---------------------------------------------------------------------------

pub const SIGHUP: u32 = 1;
pub const SIGINT: u32 = 2;
pub const SIGQUIT: u32 = 3;
pub const SIGILL: u32 = 4;
pub const SIGABRT: u32 = 6;
pub const SIGFPE: u32 = 8;
pub const SIGKILL: u32 = 9;
pub const SIGSEGV: u32 = 11;
pub const SIGPIPE: u32 = 13;
pub const SIGALRM: u32 = 14;
pub const SIGTERM: u32 = 15;
pub const SIGCHLD: u32 = 17;
pub const SIGCONT: u32 = 18;
pub const SIGSTOP: u32 = 19;

pub const SIG_DFL: u64 = 0;
pub const SIG_IGN: u64 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingSignalAction {
    None,
    Terminate(u64),
    InvokeHandler { sig: u32, handler_rip: u64 },
}

#[inline]
pub fn is_default_terminate_signal(sig: u32) -> bool {
    matches!(
        sig,
        SIGHUP
            | SIGINT
            | SIGQUIT
            | SIGILL
            | SIGABRT
            | SIGFPE
            | SIGKILL
            | SIGSEGV
            | SIGPIPE
            | SIGALRM
            | SIGTERM
    )
}

#[inline]
fn notify_cpu_if_remote(target_cpu: Option<usize>) {
    if let Some(cpu) = target_cpu {
        if cpu != crate::smp::current_cpu_id() && crate::smp::is_cpu_online(cpu) {
            crate::smp::send_reschedule_ipi(cpu);
        }
    }
}

/// Send a POSIX signal to a target process.
///
/// For `SIGKILL`:
/// - If running on the current CPU, marks `kill_pending = true` so the return/exit path terminates cleanly.
/// - If running on another CPU, marks `kill_pending = true` and sends `RESCHEDULE_IPI` to that CPU.
/// - If not currently on any CPU (`Blocked`, `Ready`, `Stopped`, `New`), transitions to `Exiting`,
///   releases all process resources outside `SCHEDULER`, marks `Terminated`, and wakes `parent_pid`.
pub fn send_signal(target_pid: u64, sig: u32) -> Result<(), &'static str> {
    if sig == 0 || sig > 31 {
        return Err("Invalid signal number");
    }
    if target_pid == 0 {
        return Err("Cannot signal idle process");
    }

    let current_cpu = crate::smp::current_cpu_id();
    let mut remote_ipi_cpu: Option<usize> = None;
    let mut cleanup_offline = false;

    {
        let mut s = SCHEDULER.lock();
        let p = s.table.get_mut(&target_pid).ok_or("Process not found")?;

        if p.state == ProcessState::Exiting
            || p.state == ProcessState::Terminated
            || p.state == ProcessState::Reaped
            || p.exited
            || p.reaped
        {
            return Err("Process already terminating or terminated");
        }

        match sig {
            SIGKILL => {
                p.exit_code = 128 + sig as u64;
                p.kill_pending = true;
                p.pending_signals |= 1 << sig;
                match p.on_cpu {
                    Some(cpu) if cpu == current_cpu => {
                        // Current CPU will call exit_current() on return from syscall/trap.
                    }
                    Some(other_cpu) => {
                        remote_ipi_cpu = Some(other_cpu);
                    }
                    None => {
                        // Target is not running on any CPU: mark Exiting now so no CPU picks it
                        // up or double-kills it, then clean up resources outside SCHEDULER.
                        p.state = ProcessState::Exiting;
                        s.ready.retain(|&x| x != target_pid);
                        s.remove_sleep(target_pid);
                        cleanup_offline = true;
                    }
                }
            }
            SIGSTOP => {
                p.state = ProcessState::Stopped;
                let on_cpu = p.on_cpu;
                s.ready.retain(|&x| x != target_pid);
                if on_cpu.is_some() && on_cpu != Some(current_cpu) {
                    remote_ipi_cpu = on_cpu;
                }
            }
            SIGCONT => {
                if p.state == ProcessState::Stopped {
                    p.state = ProcessState::Ready;
                    let on_cpu = p.on_cpu;
                    let aff = p.cpu_affinity;
                    if on_cpu.is_none() && !s.ready.contains(&target_pid) {
                        s.ready.push_back(target_pid);
                    }
                    if aff.is_some() && aff != Some(current_cpu) {
                        remote_ipi_cpu = aff;
                    }
                }
            }
            _ => {
                p.pending_signals |= 1 << sig;
                if (p.blocked_signals & (1 << sig)) == 0 {
                    let on_cpu = p.on_cpu;
                    if p.state == ProcessState::Blocked && on_cpu.is_none() {
                        p.state = ProcessState::Ready;
                        p.block_reason = None;
                        s.remove_sleep(target_pid);
                        if !s.ready.contains(&target_pid) {
                            s.ready.push_back(target_pid);
                        }
                    } else if on_cpu.is_some() && on_cpu != Some(current_cpu) {
                        remote_ipi_cpu = on_cpu;
                    }
                }
            }
        }
    }

    if cleanup_offline {
        super::lifecycle::cleanup_process_resources(target_pid);
        let mut wake_parent_cpu: Option<usize> = None;
        let mut push_killed_kernel = false;
        {
            let mut s = SCHEDULER.lock();
            let (parent_pid, is_user) = if let Some(p) = s.table.get_mut(&target_pid) {
                p.state = ProcessState::Terminated;
                p.exited = true;
                p.allowed_ports = None;
                (p.parent_pid, p.is_user)
            } else {
                (None, true)
            };
            if !is_user {
                push_killed_kernel = true;
            }
            if let Some(parent_pid) = parent_pid {
                let mut wake_parent = false;
                if let Some(parent) = s.table.get_mut(&parent_pid) {
                    let should_wake = match parent.block_reason {
                        Some(BlockReason::WaitPid(waited_child)) => waited_child == target_pid,
                        _ => parent.state == ProcessState::Blocked,
                    };
                    if should_wake {
                        parent.state = ProcessState::Ready;
                        parent.block_reason = None;
                        wake_parent = true;
                        if let Some(aff) = parent.cpu_affinity {
                            if aff >= 1 && aff != current_cpu {
                                wake_parent_cpu = Some(aff);
                            }
                        }
                    }
                    parent.pending_signals |= 1 << SIGCHLD;
                }
                if wake_parent && !s.ready.contains(&parent_pid) {
                    s.ready.push_back(parent_pid);
                }
            }
        }
        if push_killed_kernel {
            crate::task::KILLED_PROCESSES.lock().push(target_pid);
        }
        notify_cpu_if_remote(wake_parent_cpu);
        return Ok(());
    }

    notify_cpu_if_remote(remote_ipi_cpu);
    Ok(())
}

/// Inspect and consume the next deliverable signal for the current Ring-3 process.
pub fn take_pending_signal_for_current() -> PendingSignalAction {
    let mut s = SCHEDULER.lock();
    let Some(pid) = s.current() else {
        return PendingSignalAction::None;
    };
    if pid == 0 {
        return PendingSignalAction::None;
    }
    let Some(p) = s.table.get_mut(&pid) else {
        return PendingSignalAction::None;
    };
    if !p.is_user || p.exited || p.reaped {
        return PendingSignalAction::None;
    }

    if p.kill_pending || (p.pending_signals & (1 << SIGKILL)) != 0 {
        p.pending_signals &= !(1 << SIGKILL);
        let code = if p.exit_code != 0 {
            p.exit_code
        } else {
            128 + SIGKILL as u64
        };
        p.exit_code = code;
        return PendingSignalAction::Terminate(code);
    }

    let mut deliverable = p.pending_signals & !p.blocked_signals;
    while deliverable != 0 {
        let sig = deliverable.trailing_zeros();
        deliverable &= !(1 << sig);
        p.pending_signals &= !(1 << sig);

        match p.signal_handlers.get(&sig).copied().unwrap_or(SIG_DFL) {
            SIG_IGN => continue,
            SIG_DFL => {
                if is_default_terminate_signal(sig) {
                    let code = 128 + sig as u64;
                    p.exit_code = code;
                    return PendingSignalAction::Terminate(code);
                }
            }
            handler_rip => {
                return PendingSignalAction::InvokeHandler { sig, handler_rip };
            }
        }
    }

    PendingSignalAction::None
}

/// Returns `Some(exit_code)` if the current Ring-3 process has a pending fatal
/// signal (either `kill_pending` or an unmasked default-terminate signal with
/// no custom handler) that should terminate it immediately from an IRQ return.
pub fn check_fatal_signal_for_current() -> Option<u64> {
    let mut s = SCHEDULER.lock();
    let pid = s.current()?;
    if pid == 0 {
        return None;
    }
    let p = s.table.get_mut(&pid)?;
    if !p.is_user || p.exited || p.reaped {
        return None;
    }
    if p.kill_pending || (p.pending_signals & (1 << SIGKILL)) != 0 {
        let code = if p.exit_code != 0 {
            p.exit_code
        } else {
            128 + SIGKILL as u64
        };
        p.exit_code = code;
        return Some(code);
    }

    let mut deliverable = p.pending_signals & !p.blocked_signals;
    while deliverable != 0 {
        let sig = deliverable.trailing_zeros();
        deliverable &= !(1 << sig);
        let handler = p.signal_handlers.get(&sig).copied().unwrap_or(SIG_DFL);
        if handler == SIG_DFL && is_default_terminate_signal(sig) {
            p.pending_signals &= !(1 << sig);
            let code = 128 + sig as u64;
            p.exit_code = code;
            return Some(code);
        }
    }
    None
}

/// Registers a custom Ring-3 signal handler for a specific signal
pub fn register_signal_handler(sig: u32, handler_rip: u64) -> Result<(), &'static str> {
    if sig == SIGKILL || sig == SIGSTOP {
        return Err("SIGKILL and SIGSTOP cannot be caught or ignored");
    }
    if sig == 0 || sig > 31 {
        return Err("Invalid signal number");
    }

    let pid = current_pid();
    let mut s = SCHEDULER.lock();
    let p = s.table.get_mut(&pid).ok_or("Process not found")?;
    p.signal_handlers.insert(sig, handler_rip);
    Ok(())
}

/// Sets or updates the signal mask for the current process
pub fn set_signal_mask(how: u32, mask: u32) -> Result<u32, &'static str> {
    let pid = current_pid();
    let mut s = SCHEDULER.lock();
    let p = s.table.get_mut(&pid).ok_or("Process not found")?;
    let old_mask = p.blocked_signals;

    // SIGKILL (9) and SIGSTOP (19) can never be masked
    let unmaskable = (1 << SIGKILL) | (1 << SIGSTOP);
    let sanitized_mask = mask & !unmaskable;

    match how {
        0 => p.blocked_signals |= sanitized_mask,  // SIG_BLOCK
        1 => p.blocked_signals &= !sanitized_mask, // SIG_UNBLOCK
        2 => p.blocked_signals = sanitized_mask,   // SIG_SETMASK
        _ => return Err("Invalid how parameter"),
    }

    Ok(old_mask)
}
