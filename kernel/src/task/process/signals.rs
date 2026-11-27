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

/// Send a POSIX signal to a target process.
/// If `sig == SIGKILL`, immediately terminates the process and marks it as exited.
/// For other signals, records the signal into `pending_signals` unless masked by `blocked_signals`.
pub fn send_signal(target_pid: u64, sig: u32) -> Result<(), &'static str> {
    if sig == 0 || sig > 31 {
        return Err("Invalid signal number");
    }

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
            p.state = ProcessState::Terminated;
            p.exited = true;
            p.exit_code = 128 + sig as u64; // Standard Unix exit code convention
            let parent_pid = p.parent_pid;
            s.remove_sleep(target_pid);
            // Notify parent if waiting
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
                    }
                    // Deliver SIGCHLD to parent
                    parent.pending_signals |= 1 << SIGCHLD;
                }
                if wake_parent {
                    s.ready.push_back(parent_pid);
                }
            }
        }
        SIGSTOP => {
            p.state = ProcessState::Blocked;
        }
        SIGCONT => {
            if p.state == ProcessState::Blocked {
                p.state = ProcessState::Ready;
                s.ready.push_back(target_pid);
            }
        }
        _ => {
            // Check if signal is blocked
            if (p.blocked_signals & (1 << sig)) == 0 {
                p.pending_signals |= 1 << sig;
                // If the process was Blocked waiting, unblock it so it can handle the signal
                if p.state == ProcessState::Blocked {
                    p.state = ProcessState::Ready;
                    s.ready.push_back(target_pid);
                }
            }
        }
    }

    Ok(())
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
