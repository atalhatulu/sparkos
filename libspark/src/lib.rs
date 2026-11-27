#![no_std]
//! SparkOS Official Userspace SDK & Runtime Library (`libspark`)
//!
//! Provides userspace system call wrappers (`int 0x80` ABI), standard data types,
//! `libspark_ui` widget framework, and font helpers.
//!
//! ## `int 0x80` Syscall Register Convention
//! - `rax`: syscall number (`SYS_*` from `spark-abi`) on entry, return value (or negative errno) on exit
//! - `rdi`: `arg1`
//! - `rsi`: `arg2`
//! - `rdx`: `arg3`
//! - `r10`: `arg4`
//! - `r8`:  `arg5`
//! - Kernel (`syscall_entry` in `kernel/src/interrupts.rs`) preserves all GP registers except `rax`.

#[cfg(feature = "alloc")]
extern crate alloc;

pub mod sysapi;
pub mod font;
#[cfg(feature = "alloc")]
pub mod libspark_ui;
pub mod lib_userspace;

// -----------------------------------------------------------------------------
// Canonical Syscall Numbers (int 0x80 ABI)
// -----------------------------------------------------------------------------

pub use spark_abi::syscall::*;
pub use spark_abi::errno::AFFINITY_ANY;
pub use spark_abi::cap::{CapError, CapHandle, ObjectKind, Rights};
pub use spark_abi::ipc::{CapMessage, TransferMode, SERVICE_DEVICE_FD};

// -----------------------------------------------------------------------------
// Standard Error Codes
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    Success = 0,
    Invalid = 1,          // EINVAL (-22)
    NotFound = 2,         // ENOENT (-2)
    PermissionDenied = 3, // EPERM (-1) / EACCES (-13)
    BadFileDescriptor = 4,// EBADF (-9)
    WouldBlock = 5,       // EAGAIN (-11)
    OutOfMemory = 6,      // ENOMEM (-12)
    AlreadyExists = 7,    // EEXIST (-17)
    ConnectionRefused = 8,// ECONNREFUSED (-111)
    TimedOut = 9,         // ETIMEDOUT (-110)
    Fault = 10,           // EFAULT (-14)
    NotSupported = 11,    // ENOSYS (-38)
    QuotaExceeded = 12,   // EDQUOT/EQUOTA (-122)
    Io = 13,              // EIO (-5)
    Unknown = 255,
}

impl ErrorCode {
    pub fn from_i64(code: i64) -> Self {
        match code {
            0 => ErrorCode::Success,
            -1 | -13 => ErrorCode::PermissionDenied,
            -2 | -3 => ErrorCode::NotFound,
            -5 => ErrorCode::Io,
            -9 => ErrorCode::BadFileDescriptor,
            -11 => ErrorCode::WouldBlock,
            -12 => ErrorCode::OutOfMemory,
            -14 => ErrorCode::Fault,
            -17 => ErrorCode::AlreadyExists,
            -22 => ErrorCode::Invalid,
            -38 => ErrorCode::NotSupported,
            -110 => ErrorCode::TimedOut,
            -111 => ErrorCode::ConnectionRefused,
            -122 => ErrorCode::QuotaExceeded,
            _ => ErrorCode::Unknown,
        }
    }
}

// -----------------------------------------------------------------------------
// Raw Syscall Invocations
// -----------------------------------------------------------------------------

#[inline(always)]
pub unsafe fn raw_syscall0(n: u64) -> u64 {
    let ret: u64;
    core::arch::asm!("int 0x80", inout("rax") n => ret, options(nostack));
    ret
}

#[inline(always)]
pub unsafe fn raw_syscall1(n: u64, a1: u64) -> u64 {
    let ret: u64;
    core::arch::asm!("int 0x80", inout("rax") n => ret, in("rdi") a1, options(nostack));
    ret
}

#[inline(always)]
pub unsafe fn raw_syscall2(n: u64, a1: u64, a2: u64) -> u64 {
    let ret: u64;
    core::arch::asm!("int 0x80", inout("rax") n => ret, in("rdi") a1, in("rsi") a2, options(nostack));
    ret
}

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

#[inline(always)]
pub unsafe fn raw_syscall4(n: u64, a1: u64, a2: u64, a3: u64, a4: u64) -> u64 {
    let ret: u64;
    core::arch::asm!(
        "int 0x80",
        inout("rax") n => ret,
        in("rdi") a1,
        in("rsi") a2,
        in("rdx") a3,
        in("r10") a4,
        options(nostack)
    );
    ret
}

#[inline(always)]
pub unsafe fn raw_syscall5(n: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64) -> u64 {
    let ret: u64;
    core::arch::asm!(
        "int 0x80",
        inout("rax") n => ret,
        in("rdi") a1,
        in("rsi") a2,
        in("rdx") a3,
        in("r10") a4,
        in("r8") a5,
        options(nostack)
    );
    ret
}

// -----------------------------------------------------------------------------
// Process API
// -----------------------------------------------------------------------------

pub mod process {
    use super::*;

    /// Süreci belirtilen çıkış koduyla sonlandırır
    pub fn exit(code: u64) -> ! {
        unsafe {
            raw_syscall1(SYS_EXIT, code);
            loop { core::arch::asm!("hlt"); }
        }
    }

    /// CPU zaman dilimini diğer süreçlere devreder
    pub fn yield_cpu() {
        unsafe { raw_syscall0(SYS_YIELD); }
    }

    /// Çocuk sürecin sonlanmasını beklemeden kontrol eder (non-blocking)
    pub fn try_waitpid(pid: u64) -> Result<u64, ErrorCode> {
        let ret = unsafe { raw_syscall1(SYS_WAITPID, pid) as i64 };
        if ret >= 0 {
            Ok(ret as u64)
        } else {
            Err(ErrorCode::from_i64(ret))
        }
    }

    /// Çocuk sürecin sonlanmasını bekler ve çıkış kodunu döner
    pub fn waitpid(pid: u64) -> Result<u64, ErrorCode> {
        loop {
            match try_waitpid(pid) {
                Err(ErrorCode::WouldBlock) => yield_cpu(),
                res => return res,
            }
        }
    }

    /// Hedef sürece POSIX sinyali gönderir
    pub fn kill(pid: u64, sig: u32) -> Result<(), ErrorCode> {
        let ret = unsafe { raw_syscall2(SYS_KILL, pid, sig as u64) as i64 };
        if ret == 0 {
            Ok(())
        } else {
            Err(ErrorCode::from_i64(ret))
        }
    }

    /// Belirtilen sinyal için kullanıcı alanı işleyici (handler) kaydeder
    pub fn signal(sig: u32, handler: extern "C" fn(u32)) -> Result<(), ErrorCode> {
        let ret = unsafe { raw_syscall2(SYS_SIGACTION, sig as u64, handler as usize as u64) as i64 };
        if ret == 0 {
            Ok(())
        } else {
            Err(ErrorCode::from_i64(ret))
        }
    }

    /// Sürecin sinyal maskesini ayarlar
    pub fn sigprocmask(how: u32, mask: u32) -> Result<u32, ErrorCode> {
        let ret = unsafe { raw_syscall2(SYS_SIGPROCMASK, how as u64, mask as u64) as i64 };
        if ret >= 0 {
            Ok(ret as u32)
        } else {
            Err(ErrorCode::from_i64(ret))
        }
    }

    /// Sürecin CPU çekirdeği yakınlığını (affinity) okur (`None` = herhangi bir CPU)
    pub fn get_affinity(pid: u64) -> Result<Option<u32>, ErrorCode> {
        let ret = unsafe { raw_syscall1(SYS_GETAFFINITY, pid) as i64 };
        if ret >= 0 {
            let val = ret as u64;
            if val == AFFINITY_ANY {
                Ok(None)
            } else if let Ok(cpu) = u32::try_from(val) {
                Ok(Some(cpu))
            } else {
                Err(ErrorCode::Invalid)
            }
        } else if ret == spark_abi::errno::ESRCH_RET as i64 {
            Err(ErrorCode::NotFound)
        } else {
            Err(ErrorCode::from_i64(ret))
        }
    }

    /// Sürecin CPU çekirdeği yakınlığını (affinity) ayarlar (`None` = herhangi bir CPU)
    pub fn set_affinity(pid: u64, cpu: Option<u32>) -> Result<(), ErrorCode> {
        let arg = match cpu {
            Some(c) => {
                let c_u64 = c as u64;
                if c_u64 == AFFINITY_ANY {
                    return Err(ErrorCode::Invalid);
                }
                c_u64
            }
            None => AFFINITY_ANY,
        };
        let ret = unsafe { raw_syscall2(SYS_SETAFFINITY, pid, arg) as i64 };
        if ret == 0 {
            Ok(())
        } else if ret == spark_abi::errno::ESRCH_RET as i64 {
            Err(ErrorCode::NotFound)
        } else {
            Err(ErrorCode::from_i64(ret))
        }
    }
}

// -----------------------------------------------------------------------------
// FD & File I/O API
// -----------------------------------------------------------------------------

pub mod fd {
    use super::*;

    pub const O_RDONLY: u64 = 0;
    pub const O_WRONLY: u64 = 1;
    pub const O_RDWR: u64 = 2;
    pub const O_CREAT: u64 = 64;

    pub const SEEK_SET: u64 = 0;
    pub const SEEK_CUR: u64 = 1;
    pub const SEEK_END: u64 = 2;

    const MAX_PATH: usize = 256;

    /// Copies `path` into a NUL-terminated stack buffer for the kernel ABI.
    /// Rejects paths `>= MAX_PATH` bytes or containing interior NUL bytes.
    fn copy_c_path(path: &str, buf: &mut [u8; MAX_PATH]) -> Result<u64, ErrorCode> {
        let bytes = path.as_bytes();
        if bytes.len() >= MAX_PATH || bytes.contains(&0) {
            return Err(ErrorCode::Invalid);
        }
        buf[..bytes.len()].copy_from_slice(bytes);
        buf[bytes.len()] = 0;
        Ok(buf.as_ptr() as u64)
    }

    /// Dosya açar ve dosya tanıtıcısı (FD) döner
    pub fn open(path: &str, flags: u64) -> Result<u64, ErrorCode> {
        let mut buf = [0u8; MAX_PATH];
        let ptr = copy_c_path(path, &mut buf)?;
        let ret = unsafe { raw_syscall2(SYS_OPEN, ptr, flags) as i64 };
        if ret >= 0 {
            Ok(ret as u64)
        } else {
            Err(ErrorCode::from_i64(ret))
        }
    }

    /// Açık bir dosya tanıtıcısını kapatır
    pub fn close(fd: u64) -> Result<(), ErrorCode> {
        let ret = unsafe { raw_syscall1(SYS_CLOSE, fd) as i64 };
        if ret == 0 {
            Ok(())
        } else {
            Err(ErrorCode::from_i64(ret))
        }
    }

    /// Açık bir dosya tanıtıcısının okuma/yazma imlecini taşır
    pub fn lseek(fd: u64, offset: i64, whence: u64) -> Result<u64, ErrorCode> {
        let ret = unsafe { raw_syscall3(SYS_LSEEK, fd, offset as u64, whence) as i64 };
        if ret >= 0 {
            Ok(ret as u64)
        } else {
            Err(ErrorCode::from_i64(ret))
        }
    }

    /// Standart girişten veya dosyadan veri okur (fd 0: stdin)
    pub fn read(fd: u64, buf: &mut [u8]) -> Result<usize, ErrorCode> {
        let ret = unsafe { raw_syscall3(SYS_READ, fd, buf.as_mut_ptr() as u64, buf.len() as u64) as i64 };
        if ret >= 0 {
            Ok(ret as usize)
        } else {
            Err(ErrorCode::from_i64(ret))
        }
    }

    /// Standart dosya veya terminale veri yazar (fd 1: stdout, fd 2: stderr)
    pub fn write(fd: u64, buf: &[u8]) -> Result<usize, ErrorCode> {
        let ret = unsafe { raw_syscall3(SYS_WRITE, fd, buf.as_ptr() as u64, buf.len() as u64) as i64 };
        if ret >= 0 {
            Ok(ret as usize)
        } else {
            Err(ErrorCode::from_i64(ret))
        }
    }

    #[repr(C)]
    #[derive(Debug, Clone, Copy, Default)]
    pub struct FileStat {
        pub st_size: u64,
        pub st_mode: u32,
        pub st_ino: u32,
        pub st_dev: u32,
        pub _reserved: [u8; 12],
    }

    impl FileStat {
        pub fn is_dir(&self) -> bool {
            (self.st_mode & 0x4000) != 0
        }

        pub fn is_file(&self) -> bool {
            (self.st_mode & 0x8000) != 0
        }
    }

    /// Yeni bir dizin oluşturur
    pub fn mkdir(path: &str) -> Result<(), ErrorCode> {
        let mut buf = [0u8; MAX_PATH];
        let ptr = copy_c_path(path, &mut buf)?;
        let ret = unsafe { raw_syscall1(SYS_MKDIR, ptr) as i64 };
        if ret == 0 {
            Ok(())
        } else {
            Err(ErrorCode::from_i64(ret))
        }
    }

    /// Dosya veya dizin durumunu ve boyutunu sorgular
    pub fn stat(path: &str) -> Result<FileStat, ErrorCode> {
        let mut buf = [0u8; MAX_PATH];
        let ptr = copy_c_path(path, &mut buf)?;
        let mut stat_buf = FileStat::default();
        let ret = unsafe {
            raw_syscall2(
                SYS_STAT,
                ptr,
                &mut stat_buf as *mut FileStat as u64,
            ) as i64
        };
        if ret == 0 {
            Ok(stat_buf)
        } else {
            Err(ErrorCode::from_i64(ret))
        }
    }
}

// -----------------------------------------------------------------------------
// IPC API
// -----------------------------------------------------------------------------

pub mod ipc {
    use super::*;

    /// Yeni bir IPC uç noktası oluşturur
    pub fn create_endpoint(capacity: u32) -> Result<u32, ErrorCode> {
        let ret = unsafe { raw_syscall1(SYS_IPC_CREATE_ENDPOINT, capacity as u64) as i64 };
        if ret >= 0 {
            Ok(ret as u32)
        } else {
            Err(ErrorCode::from_i64(ret))
        }
    }

    /// IPC uç noktasına mesaj gönderir
    pub fn send(ep_id: u32, data: &[u8]) -> Result<(), ErrorCode> {
        let ret = unsafe {
            raw_syscall5(SYS_IPC_SEND, ep_id as u64, data.as_ptr() as u64, data.len() as u64, 0, 0) as i64
        };
        if ret == 0 {
            Ok(())
        } else {
            Err(ErrorCode::from_i64(ret))
        }
    }

    /// IPC uç noktasından non-blocking mesaj alır
    pub fn try_recv(ep_id: u32, buf: &mut [u8]) -> Result<usize, ErrorCode> {
        let ret = unsafe {
            raw_syscall5(SYS_IPC_TRY_RECV, ep_id as u64, buf.as_mut_ptr() as u64, buf.len() as u64, 0, 0) as i64
        };
        if ret >= 0 {
            Ok(ret as usize)
        } else {
            Err(ErrorCode::from_i64(ret))
        }
    }

    /// IPC uç noktasından blocking (çekirdek seviyesinde uyutan) mesaj alır (TD-MED-2)
    pub fn recv(ep_id: u32, buf: &mut [u8]) -> Result<usize, ErrorCode> {
        let ret = unsafe { raw_syscall5(SYS_IPC_RECV, ep_id as u64, buf.as_mut_ptr() as u64, buf.len() as u64, 0, 0) as i64 };
        if ret >= 0 {
            Ok(ret as usize)
        } else {
            Err(ErrorCode::from_i64(ret))
        }
    }

    /// IPC uç noktasına mesaj ve opsiyonel capability FD'si gönderir.
    /// `mode`: `TransferMode::None`, `TransferMode::Transfer` (1), `TransferMode::Lend` (2).
    pub fn send_with_cap(
        ep_id: u32,
        data: &[u8],
        attach_fd: u32,
        mode: TransferMode,
    ) -> Result<(), ErrorCode> {
        let mode_val = match mode {
            TransferMode::None => 0u64,
            TransferMode::Transfer => 1u64,
            TransferMode::Lend => 2u64,
        };
        let ret = unsafe {
            raw_syscall5(
                SYS_IPC_SEND,
                ep_id as u64,
                data.as_ptr() as u64,
                data.len() as u64,
                attach_fd as u64,
                mode_val,
            ) as i64
        };
        if ret == 0 {
            Ok(())
        } else {
            Err(ErrorCode::from_i64(ret))
        }
    }

    /// IPC uç noktasından non-blocking mesaj ve capability alır.
    /// Başarılıysa `(payload_len, out_cap, cap_status)` döner:
    /// - `out_cap`: `[fd, generation]` (8 bayt LE; capability yoksa veya geçersizse `[0, 0]`)
    /// - `cap_status`: `0` (OK / yok), `1` (CAP_REVOKED), `2` (CAP_INVALID)
    pub fn try_recv_with_cap(
        ep_id: u32,
        buf: &mut [u8],
    ) -> Result<(usize, [u32; 2], u32), ErrorCode> {
        let mut out_cap = [0u32; 2];
        let mut cap_status: u32 = 0;
        let ret = unsafe {
            raw_syscall5(
                SYS_IPC_TRY_RECV,
                ep_id as u64,
                buf.as_mut_ptr() as u64,
                buf.len() as u64,
                out_cap.as_mut_ptr() as u64,
                &mut cap_status as *mut u32 as u64,
            ) as i64
        };
        if ret >= 0 {
            Ok((ret as usize, out_cap, cap_status))
        } else {
            Err(ErrorCode::from_i64(ret))
        }
    }

    /// IPC uç noktasından blocking mesaj ve capability alır.
    pub fn recv_with_cap(
        ep_id: u32,
        buf: &mut [u8],
    ) -> Result<(usize, [u32; 2], u32), ErrorCode> {
        let mut out_cap = [0u32; 2];
        let mut cap_status: u32 = 0;
        let ret = unsafe {
            raw_syscall5(
                SYS_IPC_RECV,
                ep_id as u64,
                buf.as_mut_ptr() as u64,
                buf.len() as u64,
                out_cap.as_mut_ptr() as u64,
                &mut cap_status as *mut u32 as u64,
            ) as i64
        };
        if ret >= 0 {
            Ok((ret as usize, out_cap, cap_status))
        } else {
            Err(ErrorCode::from_i64(ret))
        }
    }

    /// Bekleyen IPC isteğini iptal eder
    pub fn cancel(ep_id: u32) -> Result<(), ErrorCode> {
        let ret = unsafe { raw_syscall1(SYS_IPC_CANCEL, ep_id as u64) as i64 };
        if ret == 0 {
            Ok(())
        } else {
            Err(ErrorCode::from_i64(ret))
        }
    }
}

// -----------------------------------------------------------------------------
// Network Socket API
// -----------------------------------------------------------------------------

pub mod net {
    use super::*;

    pub const AF_INET: u64 = 0;
    pub const SOCK_STREAM: u64 = 1;
    pub const SOCK_DGRAM: u64 = 2;

    /// Yeni bir soket oluşturur
    pub fn socket(domain: u64, kind: u64) -> Result<u64, ErrorCode> {
        let ret = unsafe { raw_syscall2(SYS_SOCKET, domain, kind) as i64 };
        if ret >= 0 {
            Ok(ret as u64)
        } else {
            Err(ErrorCode::from_i64(ret))
        }
    }

    /// Soketi uzak adrese bağlar
    pub fn connect(sock_fd: u64, ip: [u8; 4], port: u16) -> Result<(), ErrorCode> {
        let ip_u32 = u32::from_be_bytes(ip);
        let ret = unsafe { raw_syscall3(SYS_CONNECT, sock_fd, ip_u32 as u64, port as u64) as i64 };
        if ret == 0 {
            Ok(())
        } else {
            Err(ErrorCode::from_i64(ret))
        }
    }

    /// Soket üzerinden veri gönderir
    pub fn send(sock_fd: u64, buf: &[u8]) -> Result<usize, ErrorCode> {
        let ret = unsafe { raw_syscall3(SYS_SEND, sock_fd, buf.as_ptr() as u64, buf.len() as u64) as i64 };
        if ret >= 0 {
            Ok(ret as usize)
        } else {
            Err(ErrorCode::from_i64(ret))
        }
    }

    /// Soket üzerinden veri alır
    pub fn recv(sock_fd: u64, buf: &mut [u8]) -> Result<usize, ErrorCode> {
        let ret = unsafe { raw_syscall3(SYS_RECV, sock_fd, buf.as_mut_ptr() as u64, buf.len() as u64) as i64 };
        if ret >= 0 {
            Ok(ret as usize)
        } else {
            Err(ErrorCode::from_i64(ret))
        }
    }
}

// -----------------------------------------------------------------------------
// GUI Shared Memory Surface API (Faz 11/12 Hazırlık)
// -----------------------------------------------------------------------------

pub mod gui {
    use super::*;

    /// Compositor üzerinde yeni bir paylaşımlı bellek yüzeyi (surface) tahsis eder
    pub fn create_surface(width: u32, height: u32) -> Result<u64, ErrorCode> {
        let ret = unsafe { raw_syscall2(SYS_CREATE_SURFACE, width as u64, height as u64) as i64 };
        if ret >= 0 {
            Ok(ret as u64)
        } else {
            Err(ErrorCode::from_i64(ret))
        }
    }

    /// Yüzeydeki güncellenen dirty dikdörtgeni compositor'a sunar
    pub fn present_surface(surface_id: u64, x: u32, y: u32, w: u32, h: u32) -> Result<(), ErrorCode> {
        let coords = ((x as u64) << 48) | ((y as u64) << 32) | ((w as u64) << 16) | (h as u64);
        let ret = unsafe { raw_syscall2(SYS_PRESENT_SURFACE, surface_id, coords) as i64 };
        if ret == 0 {
            Ok(())
        } else {
            Err(ErrorCode::from_i64(ret))
        }
    }

    /// Yüzeyi ve ilişkili capability/shmem kaynaklarını yok eder
    pub fn destroy_surface(surface_id: u64) -> Result<(), ErrorCode> {
        let ret = unsafe { raw_syscall1(SYS_DESTROY_SURFACE, surface_id) as i64 };
        if ret == 0 {
            Ok(())
        } else {
            Err(ErrorCode::from_i64(ret))
        }
    }

    // -------------------------------------------------------------------------
    // Faz 14: GUI Toolkit (Canvas, Rect, Widgets)
    // -------------------------------------------------------------------------

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Rect {
        pub x: i32,
        pub y: i32,
        pub width: u32,
        pub height: u32,
    }

    impl Rect {
        pub const fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
            Self { x, y, width, height }
        }

        pub fn contains(&self, px: i32, py: i32) -> bool {
            px >= self.x && px < self.x + (self.width as i32) &&
            py >= self.y && py < self.y + (self.height as i32)
        }

        pub fn intersect(&self, other: &Rect) -> Option<Rect> {
            let x0 = self.x.max(other.x);
            let y0 = self.y.max(other.y);
            let x1 = (self.x + self.width as i32).min(other.x + other.width as i32);
            let y1 = (self.y + self.height as i32).min(other.y + other.height as i32);

            if x1 > x0 && y1 > y0 {
                Some(Rect::new(x0, y0, (x1 - x0) as u32, (y1 - y0) as u32))
            } else {
                None
            }
        }
    }

    pub struct Canvas<'a> {
        pub buffer: &'a mut [u32],
        pub width: u32,
        pub height: u32,
        pub clip: Rect,
    }

    impl<'a> Canvas<'a> {
        pub fn new(buffer: &'a mut [u32], width: u32, height: u32) -> Self {
            let clip = Rect::new(0, 0, width, height);
            Self { buffer, width, height, clip }
        }

        pub fn set_clip(&mut self, clip: Rect) {
            self.clip = clip;
        }

        pub fn fill_rect(&mut self, rect: &Rect, color: u32) {
            if let Some(target) = self.clip.intersect(rect) {
                let start_x = target.x.max(0) as u32;
                let start_y = target.y.max(0) as u32;
                let end_x = ((target.x + target.width as i32) as u32).min(self.width);
                let end_y = ((target.y + target.height as i32) as u32).min(self.height);

                for y in start_y..end_y {
                    let row_offset = (y * self.width) as usize;
                    for x in start_x..end_x {
                        let idx = row_offset + (x as usize);
                        if idx < self.buffer.len() {
                            self.buffer[idx] = color;
                        }
                    }
                }
            }
        }

        pub fn draw_border(&mut self, rect: &Rect, thickness: u32, color: u32) {
            if thickness == 0 { return; }
            // Top border
            self.fill_rect(&Rect::new(rect.x, rect.y, rect.width, thickness), color);
            // Bottom border
            self.fill_rect(&Rect::new(rect.x, rect.y + rect.height as i32 - thickness as i32, rect.width, thickness), color);
            // Left border
            self.fill_rect(&Rect::new(rect.x, rect.y, thickness, rect.height), color);
            // Right border
            self.fill_rect(&Rect::new(rect.x + rect.width as i32 - thickness as i32, rect.y, thickness, rect.height), color);
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ButtonState {
        Normal,
        Hover,
        Pressed,
    }

    #[derive(Debug, Clone)]
    pub struct Button {
        pub bounds: Rect,
        pub text: &'static str,
        pub state: ButtonState,
        pub dirty: bool,
        pub clicks: u32,
    }

    impl Button {
        pub fn new(bounds: Rect, text: &'static str) -> Self {
            Self {
                bounds,
                text,
                state: ButtonState::Normal,
                dirty: true,
                clicks: 0,
            }
        }

        pub fn draw(&self, canvas: &mut Canvas) {
            let color = match self.state {
                ButtonState::Normal => 0xFF3B82F6,  // Blue
                ButtonState::Hover => 0xFF60A5FA,   // Light Blue
                ButtonState::Pressed => 0xFF1D4ED8, // Dark Blue
            };
            canvas.fill_rect(&self.bounds, color);
            canvas.draw_border(&self.bounds, 2, 0xFFFFFFFF);
        }

        pub fn handle_event(&mut self, ev: &crate::event::InputEvent) -> bool {
            let inside = self.bounds.contains(ev.mouse_x, ev.mouse_y);
            match ev.kind {
                crate::event::EVENT_MOUSE_MOVE => { // MouseMove
                    let new_state = if inside { ButtonState::Hover } else { ButtonState::Normal };
                    if self.state != new_state {
                        self.state = new_state;
                        self.dirty = true;
                        return true;
                    }
                }
                4 => { // MouseDown
                    if inside {
                        self.state = ButtonState::Pressed;
                        self.dirty = true;
                        return true;
                    }
                }
                5 => { // MouseUp
                    if self.state == ButtonState::Pressed && inside {
                        self.clicks += 1;
                        self.state = ButtonState::Hover;
                        self.dirty = true;
                        return true;
                    } else if self.state != ButtonState::Normal {
                        self.state = ButtonState::Normal;
                        self.dirty = true;
                    }
                }
                _ => {}
            }
            false
        }
    }

    #[derive(Debug, Clone)]
    pub struct Label {
        pub bounds: Rect,
        pub text: &'static str,
        pub color: u32,
        pub dirty: bool,
    }

    impl Label {
        pub fn new(bounds: Rect, text: &'static str, color: u32) -> Self {
            Self { bounds, text, color, dirty: true }
        }

        pub fn draw(&self, canvas: &mut Canvas) {
            canvas.fill_rect(&self.bounds, self.color);
        }
    }
}

// -----------------------------------------------------------------------------
// Input & Event API (Faz 13)
// -----------------------------------------------------------------------------

pub mod event {
    use super::*;

    pub use spark_abi::input::{
        EVENT_KEY_DOWN, EVENT_KEY_UP, EVENT_MOUSE_DOWN, EVENT_MOUSE_MOVE, EVENT_MOUSE_SCROLL,
        EVENT_MOUSE_UP, INPUT_OP_POLL_EVENT, INPUT_OP_REGISTER_CLIENT, INPUT_OP_SEND_EVENT,
        INPUT_OP_SET_FOCUS, InputEvent, InputRequest, InputResponse,
    };

    #[repr(u8)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum EventType {
        None = 0,
        KeyDown = 1,
        KeyUp = 2,
        MouseMove = 3,
        MouseDown = 4,
        MouseUp = 5,
        MouseWheel = 6,
    }

    /// Legacy `SYS_POLL_EVENT` (`kernel::input::InputEvent`, `legacy-desktop` feature)
    /// wire-format yapısı. IPC tabanlı Input Service olayları için `InputEvent`
    /// (`spark_abi::input::InputEvent`) kullanılır.
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct LegacyInputEvent {
        pub event_type: u8,
        pub modifiers: u8,
        pub key_code: u8,
        pub mouse_button: u8,
        pub wheel_delta: i8,
        pub _reserved: [u8; 3],
        pub mouse_x: i32,
        pub mouse_y: i32,
        pub timestamp: u64,
        pub _padding: [u8; 8],
    }

    const _: () = {
        assert!(core::mem::size_of::<InputEvent>() == 32);
        assert!(core::mem::offset_of!(InputEvent, kind) == 0);
        assert!(core::mem::offset_of!(InputEvent, keycode) == 4);
        assert!(core::mem::offset_of!(InputEvent, modifiers) == 8);
        assert!(core::mem::offset_of!(InputEvent, mouse_x) == 12);
        assert!(core::mem::offset_of!(InputEvent, mouse_y) == 16);
        assert!(core::mem::offset_of!(InputEvent, buttons) == 20);
        assert!(core::mem::offset_of!(InputEvent, timestamp_ms) == 24);

        assert!(core::mem::size_of::<LegacyInputEvent>() == 32);
        assert!(core::mem::offset_of!(LegacyInputEvent, event_type) == 0);
        assert!(core::mem::offset_of!(LegacyInputEvent, modifiers) == 1);
        assert!(core::mem::offset_of!(LegacyInputEvent, key_code) == 2);
        assert!(core::mem::offset_of!(LegacyInputEvent, mouse_button) == 3);
        assert!(core::mem::offset_of!(LegacyInputEvent, wheel_delta) == 4);
        assert!(core::mem::offset_of!(LegacyInputEvent, mouse_x) == 8);
        assert!(core::mem::offset_of!(LegacyInputEvent, mouse_y) == 12);
        assert!(core::mem::offset_of!(LegacyInputEvent, timestamp) == 16);
    };

    /// Sıradaki olayı IPC üzerinden okur (Non-blocking, `spark_abi::input::InputEvent` ABI)
    pub fn poll(ep_id: u32) -> Option<InputEvent> {
        let mut buf = [0u8; core::mem::size_of::<InputEvent>()];
        match ipc::try_recv(ep_id, &mut buf) {
            Ok(len) if len >= core::mem::size_of::<InputEvent>() => {
                let ev = unsafe { core::ptr::read_unaligned(buf.as_ptr() as *const InputEvent) };
                Some(ev)
            }
            _ => None,
        }
    }

    /// Olay gelene kadar çekirdek seviyesinde bekler (Blocking IPC, `spark_abi::input::InputEvent` ABI)
    pub fn next(ep_id: u32) -> InputEvent {
        let mut buf = [0u8; core::mem::size_of::<InputEvent>()];
        loop {
            match ipc::recv(ep_id, &mut buf) {
                Ok(len) if len >= core::mem::size_of::<InputEvent>() => {
                    return unsafe { core::ptr::read_unaligned(buf.as_ptr() as *const InputEvent) };
                }
                _ => {
                    process::yield_cpu();
                }
            }
        }
    }

    /// Legacy `SYS_POLL_EVENT` syscall sarmalayıcısı (`legacy-desktop` feature).
    pub fn poll_syscall() -> Result<Option<LegacyInputEvent>, ErrorCode> {
        let mut ev = LegacyInputEvent {
            event_type: 0,
            modifiers: 0,
            key_code: 0,
            mouse_button: 0,
            wheel_delta: 0,
            _reserved: [0; 3],
            mouse_x: 0,
            mouse_y: 0,
            timestamp: 0,
            _padding: [0; 8],
        };
        let ret = unsafe {
            raw_syscall1(SYS_POLL_EVENT, &mut ev as *mut LegacyInputEvent as u64) as i64
        };
        match ret {
            1 => Ok(Some(ev)),
            0 => Ok(None),
            _ => Err(ErrorCode::from_i64(ret)),
        }
    }
}

// -----------------------------------------------------------------------------
// Graphical Terminal & Shell API (Faz 15)
// -----------------------------------------------------------------------------

pub mod terminal {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Cell {
        pub ch: u8,
        pub fg: u32,
        pub bg: u32,
    }

    impl Cell {
        pub const fn new(ch: u8, fg: u32, bg: u32) -> Self {
            Self { ch, fg, bg }
        }
    }

    #[derive(Debug, Clone)]
    pub struct TextGrid<const COLS: usize, const ROWS: usize> {
        pub cells: [[Cell; COLS]; ROWS],
        pub cursor_x: usize,
        pub cursor_y: usize,
    }

    impl<const COLS: usize, const ROWS: usize> TextGrid<COLS, ROWS> {
        pub const fn new(default_fg: u32, default_bg: u32) -> Self {
            let empty_cell = Cell::new(b' ', default_fg, default_bg);
            Self {
                cells: [[empty_cell; COLS]; ROWS],
                cursor_x: 0,
                cursor_y: 0,
            }
        }

        pub fn clear(&mut self, fg: u32, bg: u32) {
            let empty = Cell::new(b' ', fg, bg);
            for r in 0..ROWS {
                for c in 0..COLS {
                    self.cells[r][c] = empty;
                }
            }
            self.cursor_x = 0;
            self.cursor_y = 0;
        }

        pub fn scroll_up(&mut self, fg: u32, bg: u32) {
            for r in 1..ROWS {
                self.cells[r - 1] = self.cells[r];
            }
            let empty = Cell::new(b' ', fg, bg);
            for c in 0..COLS {
                self.cells[ROWS - 1][c] = empty;
            }
            self.cursor_y = ROWS.saturating_sub(1);
        }

        pub fn put_char(&mut self, ch: u8, fg: u32, bg: u32) {
            match ch {
                b'\n' => {
                    self.cursor_x = 0;
                    if self.cursor_y + 1 >= ROWS {
                        self.scroll_up(fg, bg);
                    } else {
                        self.cursor_y += 1;
                    }
                }
                b'\r' => {
                    self.cursor_x = 0;
                }
                0x08 => { // Backspace
                    if self.cursor_x > 0 {
                        self.cursor_x -= 1;
                        self.cells[self.cursor_y][self.cursor_x] = Cell::new(b' ', fg, bg);
                    }
                }
                _ => {
                    if self.cursor_x >= COLS {
                        self.cursor_x = 0;
                        if self.cursor_y + 1 >= ROWS {
                            self.scroll_up(fg, bg);
                        } else {
                            self.cursor_y += 1;
                        }
                    }
                    self.cells[self.cursor_y][self.cursor_x] = Cell::new(ch, fg, bg);
                    self.cursor_x += 1;
                }
            }
        }

        pub fn write_str(&mut self, s: &str, fg: u32, bg: u32) {
            for b in s.bytes() {
                self.put_char(b, fg, bg);
            }
        }
    }
}

// -----------------------------------------------------------------------------
// Filesystem & VFS API (Faz 16)
// -----------------------------------------------------------------------------

pub mod fs {
    use super::*;

    pub use super::fd::{open, close, lseek, read, write, stat, FileStat, O_RDONLY, O_WRONLY, O_RDWR, O_CREAT, SEEK_SET, SEEK_CUR, SEEK_END};

    /// Yeni bir dizin oluşturur
    pub fn mkdir(path: &str) -> Result<(), ErrorCode> {
        super::fd::mkdir(path)
    }

    /// Dosya veya dizini siler (henüz çekirdek syscall'ı mevcut değil)
    pub fn unlink(path: &str) -> Result<(), ErrorCode> {
        let _ = path;
        Err(ErrorCode::NotSupported)
    }
}

// -----------------------------------------------------------------------------
// Top-Level Convenience Re-exports
// -----------------------------------------------------------------------------

pub use process::{exit, yield_cpu, waitpid};
pub use fd::{open, close, read, write};

// -----------------------------------------------------------------------------
// Formatted Output (`print!` / `println!`)
// -----------------------------------------------------------------------------

pub struct Stdout;

impl core::fmt::Write for Stdout {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let _ = fd::write(1, s.as_bytes());
        Ok(())
    }
}

#[doc(hidden)]
pub fn _print(args: core::fmt::Arguments) {
    use core::fmt::Write;
    let _ = Stdout.write_fmt(args);
}

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => ($crate::_print(format_args!($($arg)*)));
}

#[macro_export]
macro_rules! println {
    () => ($crate::print!("\n"));
    ($($arg:tt)*) => ($crate::print!("{}\n", format_args!($($arg)*)));
}
