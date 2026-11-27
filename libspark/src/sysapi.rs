//! SparkOS Userspace System Call API Documentation and Constants.
//!
//! This module defines the available system calls that can be executed from
//! Ring 3 applications via the `int 0x80` interrupt.

/// Represents information about a single system call.
#[derive(Debug, Clone, Copy)]
pub struct SyscallInfo {
    pub number: u64,
    pub name: &'static str,
    pub description: &'static str,
}

pub use spark_abi::syscall::*;

/// Static table of all supported system calls in SparkOS 2.0.
pub static SYSCALLS: &[SyscallInfo] = &[
    SyscallInfo {
        number: SYS_READ,
        name: "sys_read",
        description: "Read from a file descriptor into a buffer.",
    },
    SyscallInfo {
        number: SYS_EXIT,
        name: "sys_exit",
        description: "Terminate the current application.",
    },
    SyscallInfo {
        number: SYS_OPEN,
        name: "sys_open",
        description: "Open a file and return a file descriptor.",
    },
    SyscallInfo {
        number: SYS_CLOSE,
        name: "sys_close",
        description: "Close an open file descriptor.",
    },
    SyscallInfo {
        number: SYS_WRITE,
        name: "sys_write",
        description: "Write from a buffer to a file descriptor (1/2 for terminal).",
    },
    SyscallInfo {
        number: SYS_LSEEK,
        name: "sys_lseek",
        description: "Reposition the file offset of a file descriptor.",
    },
    SyscallInfo {
        number: SYS_YIELD,
        name: "sys_yield",
        description: "Cooperatively yield the CPU so other kernel tasks progress.",
    },
    SyscallInfo {
        number: SYS_SOCKET,
        name: "sys_socket",
        description: "Create a socket (network domain) and return its file descriptor.",
    },
    SyscallInfo {
        number: SYS_CONNECT,
        name: "sys_connect",
        description: "Connect a socket to a remote (IP, port) endpoint.",
    },
    SyscallInfo {
        number: SYS_SEND,
        name: "sys_send",
        description: "Send data over a connected socket.",
    },
    SyscallInfo {
        number: SYS_RECV,
        name: "sys_recv",
        description: "Receive data from a socket into a buffer.",
    },
    SyscallInfo {
        number: SYS_FORK,
        name: "sys_fork",
        description: "Removed in microkernel spawn model (returns -ENOSYS).",
    },
    SyscallInfo {
        number: SYS_EXEC,
        name: "sys_exec",
        description: "Spawn/replace a process with an ELF image (requires EXECUTE capability).",
    },
    SyscallInfo {
        number: SYS_WAITPID,
        name: "sys_waitpid",
        description: "Wait for a child process to exit and collect its exit code.",
    },
    SyscallInfo {
        number: SYS_IPC_SEND,
        name: "sys_ipc_send",
        description: "Send a byte payload + optional capability over an IPC endpoint (WRITE right).",
    },
    SyscallInfo {
        number: SYS_IPC_RECV,
        name: "sys_ipc_recv",
        description: "Blocking receive from an IPC endpoint (READ right).",
    },
    SyscallInfo {
        number: SYS_IOPERM,
        name: "sys_ioperm",
        description: "Bind a port I/O range to the calling process (requires IO right).",
    },
    SyscallInfo {
        number: SYS_IPC_TRY_RECV,
        name: "sys_ipc_try_recv",
        description: "Non-blocking receive from an IPC endpoint; EAGAIN when empty.",
    },
    SyscallInfo {
        number: SYS_IPC_CREATE_ENDPOINT,
        name: "sys_ipc_create_endpoint",
        description: "Create a new IPC endpoint and grant a capability in the caller table.",
    },
    SyscallInfo {
        number: SYS_IPC_BIND_IRQ,
        name: "sys_ipc_bind_irq",
        description: "Bind a hardware IRQ line to an IPC endpoint.",
    },
    SyscallInfo {
        number: SYS_MAP_DMA,
        name: "sys_map_dma",
        description: "Map a capability-gated DMA memory region into the caller.",
    },
    SyscallInfo {
        number: SYS_NET_SEND_FRAME,
        name: "sys_net_send_frame",
        description: "Send a zero-copy L2 Ethernet frame.",
    },
    SyscallInfo {
        number: SYS_NET_RECV_FRAME,
        name: "sys_net_recv_frame",
        description: "Receive a zero-copy L2 Ethernet frame.",
    },
    SyscallInfo {
        number: SYS_IPC_CANCEL,
        name: "sys_ipc_cancel",
        description: "Cooperatively cancel a blocked IPC operation.",
    },
    SyscallInfo {
        number: SYS_IPC_CREATE_SLOT,
        name: "sys_ipc_create_slot",
        description: "Allocate a capability receive slot.",
    },
    SyscallInfo {
        number: SYS_CREATE_SURFACE,
        name: "sys_create_surface",
        description: "Create a compositor graphics surface.",
    },
    SyscallInfo {
        number: SYS_PRESENT_SURFACE,
        name: "sys_present_surface",
        description: "Present a compositor graphics surface.",
    },
    SyscallInfo {
        number: SYS_DESTROY_SURFACE,
        name: "sys_destroy_surface",
        description: "Destroy a compositor graphics surface.",
    },
    SyscallInfo {
        number: SYS_CREATE_WINDOW,
        name: "sys_create_window",
        description: "Create a window backed by a surface.",
    },
    SyscallInfo {
        number: SYS_DESTROY_WINDOW,
        name: "sys_destroy_window",
        description: "Destroy a window.",
    },
    SyscallInfo {
        number: SYS_MOVE_WINDOW,
        name: "sys_move_window",
        description: "Move a window to new coordinates.",
    },
    SyscallInfo {
        number: SYS_MINIMIZE_WINDOW,
        name: "sys_minimize_window",
        description: "Minimize a window.",
    },
    SyscallInfo {
        number: SYS_RESTORE_WINDOW,
        name: "sys_restore_window",
        description: "Restore a minimized window.",
    },
    SyscallInfo {
        number: SYS_POLL_EVENT,
        name: "sys_poll_event",
        description: "Poll the next input/window event.",
    },
    SyscallInfo {
        number: SYS_SETAFFINITY,
        name: "sys_setaffinity",
        description: "Set CPU affinity mask for a process.",
    },
    SyscallInfo {
        number: SYS_GETAFFINITY,
        name: "sys_getaffinity",
        description: "Get CPU affinity mask for a process.",
    },
    SyscallInfo {
        number: SYS_MKDIR,
        name: "sys_mkdir",
        description: "Create a directory at the specified path.",
    },
    SyscallInfo {
        number: SYS_STAT,
        name: "sys_stat",
        description: "Query file metadata (size, kind) for a path.",
    },
    SyscallInfo {
        number: SYS_KILL,
        name: "sys_kill",
        description: "Send a signal to a process.",
    },
    SyscallInfo {
        number: SYS_SIGACTION,
        name: "sys_sigaction",
        description: "Register a signal handler for the current process.",
    },
    SyscallInfo {
        number: SYS_SIGPROCMASK,
        name: "sys_sigprocmask",
        description: "Update the blocked signal mask for the current process.",
    },
];

/// Returns the table of available system calls.
pub fn syscall_table() -> &'static [SyscallInfo] {
    SYSCALLS
}

// -----------------------------------------------------------------------------
// Faz 7: Userspace Syscall Wrappers (`lib/sysapi` ABI)
// -----------------------------------------------------------------------------

/// Raw system call invocation via `int 0x80`
#[inline(always)]
pub unsafe fn raw_syscall3(n: u64, a1: u64, a2: u64, a3: u64) -> u64 {
    let ret: u64;
    core::arch::asm!(
        "int 0x80",
        inout("rax") n => ret,
        in("rdi") a1,
        in("rsi") a2,
        in("rdx") a3,
        options(nostack)
    );
    ret
}

/// Standard output write
pub fn write(fd: u64, buf: &[u8]) -> i64 {
    unsafe { raw_syscall3(SYS_WRITE, fd, buf.as_ptr() as u64, buf.len() as u64) as i64 }
}

/// Standard input read
pub fn read(fd: u64, buf: &mut [u8]) -> i64 {
    unsafe { raw_syscall3(SYS_READ, fd, buf.as_mut_ptr() as u64, buf.len() as u64) as i64 }
}

/// Process exit
pub fn exit(code: u64) -> ! {
    unsafe {
        raw_syscall3(SYS_EXIT, code, 0, 0);
        loop { core::arch::asm!("hlt"); }
    }
}

/// Cooperative yield
pub fn yield_cpu() {
    unsafe { raw_syscall3(SYS_YIELD, 0, 0, 0); }
}
