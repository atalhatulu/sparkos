use spark_abi::errno::{EACCES_RET, EBADF_RET, EFAULT_RET, EINVAL_RET, EIO_RET, ENOENT_RET, ENOMEM_RET};

pub const SYS_OPEN: u64 = 2;
pub const SYS_READ: u64 = 0;
pub const SYS_CLOSE: u64 = 3;
pub const SYS_LSEEK: u64 = 8;

/// Maximum accepted path length (bytes), including the trailing NUL.
const MAX_PATH: usize = 256;

fn read_path_cstr(path_ptr: u64) -> Result<alloc::string::String, u64> {
    crate::sec_mem::read_user_cstr(path_ptr, MAX_PATH).map_err(|e| {
        if e == "invalid utf-8" {
            EINVAL_RET
        } else {
            EFAULT_RET
        }
    })
}

fn map_fd_err(e: &'static str) -> u64 {
    match e {
        "No free fd" | "Too many open process tables" => ENOMEM_RET,
        "File not found" => ENOENT_RET,
        "Invalid fd" | "Bad fd flags for reading" | "Bad fd flags for writing" => EBADF_RET,
        "Invalid whence" | "Invalid offset" => EINVAL_RET,
        _ => EIO_RET,
    }
}

pub fn sys_open(path_ptr: u64, flags: u64) -> u64 {
    let path = match read_path_cstr(path_ptr) {
        Ok(p) => p,
        Err(errno) => {
            crate::serial_println!("[SYSCALL] sys_open Error: invalid path");
            return errno;
        }
    };

    let pid = crate::task::process::current_pid();
    match crate::fd::open_for_pid(pid, &path, flags as u32) {
        Ok(fd) => {
            // Asama 2 (B2 provision): başarılı açılan her fd için capability
            // kaydı oluştur ve aktif process'in cap_table'ına ekle.
            // SYS_CLOSE Rights::DESTROY (128) gerektirdiği için READ|WRITE|DESTROY verilir.
            let cap = match crate::cap::create_object(crate::cap::ObjectKind::Fd) {
                Ok(c) => c,
                Err(_) => {
                    let _ = crate::fd::close_for_pid(pid, fd);
                    return ENOMEM_RET;
                }
            };
            let rights = crate::cap::Rights::READ
                | crate::cap::Rights::WRITE
                | crate::cap::Rights::DESTROY;
            if let Err(e) = crate::syscall_cap::add_fd_to_current(fd as u32, cap, rights) {
                let _ = crate::cap::close(cap);
                let _ = crate::fd::close_for_pid(pid, fd);
                return match e {
                    crate::cap::CapError::Exhausted => ENOMEM_RET,
                    crate::cap::CapError::NotFound => EBADF_RET,
                    _ => EACCES_RET,
                };
            }
            // add_fd_to_current granted a child handle into cap_table; release the
            // temporary root handle so CapSlot does not leak on every sys_open.
            let _ = crate::cap::close(cap);
            fd as u64
        }
        Err(e) => {
            crate::serial_println!("[SYSCALL] sys_open Error: {}", e);
            map_fd_err(e)
        }
    }
}

/// Maximum kernel staging buffer size per `sys_read` / `sys_write` chunk (64 KiB).
const MAX_RW_CHUNK: usize = 64 * 1024;

pub fn sys_read(fd: u64, buf_ptr: u64, len: u64) -> u64 {
    let len_usize = len as usize;
    if crate::sec_mem::check_user_write_range(buf_ptr, len_usize).is_err() {
        crate::serial_println!("[SYSCALL] sys_read Error: invalid buffer (EFAULT)");
        return EFAULT_RET;
    }

    let pid = crate::task::process::current_pid();
    if len_usize == 0 {
        return match crate::fd::read_for_pid(pid, fd as usize, &mut []) {
            Ok(bytes_read) => bytes_read as u64,
            Err(e) => {
                crate::serial_println!("[SYSCALL] sys_read Error: {}", e);
                map_fd_err(e)
            }
        };
    }

    let mut kbuf = alloc::vec![0u8; len_usize.min(MAX_RW_CHUNK)];
    let mut total = 0usize;
    while total < len_usize {
        let step = (len_usize - total).min(kbuf.len());
        match crate::fd::read_for_pid(pid, fd as usize, &mut kbuf[..step]) {
            Ok(0) => break,
            Ok(n) => {
                if crate::sec_mem::copy_to_user(buf_ptr + total as u64, &kbuf[..n]).is_err() {
                    return if total > 0 { total as u64 } else { EFAULT_RET };
                }
                total += n;
                if n < step {
                    break;
                }
            }
            Err(e) => {
                if total > 0 {
                    return total as u64;
                }
                crate::serial_println!("[SYSCALL] sys_read Error: {}", e);
                return map_fd_err(e);
            }
        }
    }
    total as u64
}

pub fn sys_write(fd: u64, buf_ptr: u64, len: u64) -> u64 {
    let len_usize = len as usize;
    if crate::sec_mem::check_user_read_range(buf_ptr, len_usize).is_err() {
        crate::serial_println!("[SYSCALL] sys_write Error: invalid buffer (EFAULT)");
        return EFAULT_RET;
    }

    let pid = crate::task::process::current_pid();
    if len_usize == 0 {
        return match crate::fd::write_for_pid(pid, fd as usize, &[]) {
            Ok(bytes_written) => bytes_written as u64,
            Err(e) => {
                crate::serial_println!("[SYSCALL] sys_write Error: {}", e);
                map_fd_err(e)
            }
        };
    }

    let mut kbuf = alloc::vec![0u8; len_usize.min(MAX_RW_CHUNK)];
    let mut total = 0usize;
    while total < len_usize {
        let step = (len_usize - total).min(kbuf.len());
        if crate::sec_mem::copy_from_user(buf_ptr + total as u64, &mut kbuf[..step]).is_err() {
            return if total > 0 { total as u64 } else { EFAULT_RET };
        }
        match crate::fd::write_for_pid(pid, fd as usize, &kbuf[..step]) {
            Ok(0) => break,
            Ok(n) => {
                total += n;
                if n < step {
                    break;
                }
            }
            Err(e) => {
                if total > 0 {
                    return total as u64;
                }
                crate::serial_println!("[SYSCALL] sys_write Error: {}", e);
                return map_fd_err(e);
            }
        }
    }
    total as u64
}

pub fn sys_close(fd: u64) -> u64 {
    // Asama 2 (G1): capability kaydını önce cap_table'dan kaldır (entry leak
    // olmasın). Per-process FD tablosu kapatılmadan önce close_fd yapılır ki handle release
    // edilsin.
    let pid = crate::task::process::current_pid();
    let _ = crate::syscall_cap::remove_fd_from_current(fd as u32);
    match crate::fd::close_for_pid(pid, fd as usize) {
        Ok(_) => 0,
        Err(e) => {
            crate::serial_println!("[SYSCALL] sys_close Error: {}", e);
            map_fd_err(e)
        }
    }
}

pub fn sys_lseek(fd: u64, offset: i64, whence: u64) -> u64 {
    let pid = crate::task::process::current_pid();
    match crate::fd::lseek_for_pid(pid, fd as usize, offset as isize, whence as u32) {
        Ok(new_offset) => new_offset as u64,
        Err(e) => {
            crate::serial_println!("[SYSCALL] sys_lseek Error: {}", e);
            map_fd_err(e)
        }
    }
}

// ---------------------------------------------------------------------------
//  Filesystem helper (fs/fd scope only). These are NOT syscall handlers; they
//  are thin, binary-safe wrappers that let the future exec/load path pull a
//  program (e.g. `/bin/hello`) out of the filesystem by full path. They live
//  here so callers that already import syscall_storage can reach them without
//  touching the `fs` module directly.
// ---------------------------------------------------------------------------

/// Reads the full contents of `path` (absolute or relative) as raw bytes,
/// resolving through the SPFS root mount. Binary-safe: returns the exact ELF
/// bytes of a seeded builtin program, not a UTF-8-decoded string.
pub fn fs_read_file_bytes(path: &str) -> Result<alloc::vec::Vec<u8>, &'static str> {
    crate::fs::read_file_from_path(path)
}

/// Reads `len` bytes at `offset` from `path` into `buf`. Returns the number of
/// bytes actually read (0 at EOF). This is the chunked primitive an exec loader
/// would use to page a userland image in from the SPFS.
pub fn fs_read_file_chunk(
    path: &str,
    offset: usize,
    buf: &mut [u8],
) -> Result<usize, &'static str> {
    crate::fs::read_file_from_path_chunk(path, offset, buf)
}

/// Full-path existence probe (covers both seeded binaries and SPFS text files).
pub fn fs_path_exists(path: &str) -> bool {
    crate::fs::file_exists(path)
}

/// Full-path size probe (bytes). Mirrors `get_file_size_from_path`.
pub fn fs_path_size(path: &str) -> Result<usize, &'static str> {
    crate::fs::get_file_size_from_path(path)
}

/// Linux-style stat buffer (minimal 32-byte layout for SparkOS Ring 3)
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct StatBuf {
    pub st_size: u64,
    pub st_mode: u32,  // 0x4000 = Directory (S_IFDIR), 0x8000 = Regular File (S_IFREG)
    pub st_ino: u32,
    pub st_dev: u32,
    pub _reserved: [u8; 12],
}

pub fn sys_mkdir(path_ptr: u64) -> u64 {
    let path = match read_path_cstr(path_ptr) {
        Ok(p) => p,
        Err(errno) => return errno,
    };

    match crate::fs::mkdir(&path) {
        Ok(_) => 0,
        Err(e) => {
            crate::serial_println!("[SYSCALL] sys_mkdir Error: {}", e);
            EIO_RET
        }
    }
}

pub fn sys_stat(path_ptr: u64, stat_ptr: u64) -> u64 {
    let path = match read_path_cstr(path_ptr) {
        Ok(p) => p,
        Err(errno) => return errno,
    };

    let stat = if crate::fs::is_dir(&path) {
        StatBuf {
            st_size: 4096,
            st_mode: 0x4000 | 0o755, // S_IFDIR | rwxr-xr-x
            st_ino: 1,
            st_dev: 0,
            _reserved: [0; 12],
        }
    } else if let Ok(size) = crate::fs::get_file_size(&path) {
        StatBuf {
            st_size: size as u64,
            st_mode: 0x8000 | 0o644, // S_IFREG | rw-r--r--
            st_ino: 2,
            st_dev: 0,
            _reserved: [0; 12],
        }
    } else {
        return ENOENT_RET;
    };

    let stat_bytes = unsafe {
        core::slice::from_raw_parts(&stat as *const _ as *const u8, core::mem::size_of::<StatBuf>())
    };
    if crate::sec_mem::copy_to_user(stat_ptr, stat_bytes).is_err() {
        return EFAULT_RET;
    }
    0
}
