use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use crate::fs;
use crate::irq_mutex::IrqMutex;

pub const O_RDONLY: u32 = 0;
pub const O_WRONLY: u32 = 1;
pub const O_RDWR: u32 = 2;
pub const O_CREAT: u32 = 64;

pub const SEEK_SET: u32 = 0;
pub const SEEK_CUR: u32 = 1;
pub const SEEK_END: u32 = 2;

pub const MAX_FDS_PER_PROCESS: usize = 256;
pub const MAX_PROCESS_FD_TABLES: usize = 1024;

#[derive(Clone)]
pub struct FileDescriptor {
    pub fd: usize,
    pub path: String, // node referansı/pointer yerine yol kullanıyoruz
    pub offset: usize,
    pub flags: u32,
    pub ref_count: usize,
    pub seeded: bool,
}

#[inline]
fn can_read(flags: u32) -> bool {
    !(flags & O_WRONLY != 0 && flags & O_RDWR == 0)
}

#[inline]
fn can_write(flags: u32) -> bool {
    flags & O_WRONLY != 0 || flags & O_RDWR != 0
}

fn probe_or_create_path(path: &str, flags: u32) -> Result<bool, &'static str> {
    // VFS kontrolü. Seeded binaries (e.g. /bin/hello) are backed by the
    // binary-safe store and are always openable, even though their SPFS
    // tree node is only a placeholder.
    let seeded = fs::is_seeded_binary(path);
    let exists = seeded || fs::file_exists(path) || (!fs::is_dir(path) && fs::read_file(path).is_ok());
    if !exists {
        if flags & O_CREAT != 0 {
            fs::write_file(path, "")?;
        } else {
            return Err("File not found");
        }
    }
    Ok(seeded)
}

fn vfs_read_chunk(path: &str, seeded: bool, offset: usize, buf: &mut [u8]) -> Result<usize, &'static str> {
    // Route seeded binaries (byte-exact ELF) through the binary-safe
    // path reader; everything else keeps the legacy UTF-8 chunk path.
    if seeded || fs::is_seeded_binary(path) {
        fs::read_file_from_path_chunk(path, offset, buf)
    } else {
        fs::read_file_chunk(path, offset, buf)
    }
}

fn vfs_file_size(path: &str, seeded: bool) -> Result<usize, &'static str> {
    if seeded || fs::is_seeded_binary(path) {
        fs::get_file_size_from_path(path)
    } else {
        fs::get_file_size(path)
    }
}

fn compute_seek_offset(
    cur_offset: usize,
    content_len: usize,
    offset: isize,
    whence: u32,
) -> Result<usize, &'static str> {
    let cur_isize = isize::try_from(cur_offset).map_err(|_| "Invalid offset")?;
    let len_isize = isize::try_from(content_len).map_err(|_| "Invalid offset")?;
    let new_offset = match whence {
        SEEK_SET => offset,
        SEEK_CUR => cur_isize.checked_add(offset).ok_or("Invalid offset")?,
        SEEK_END => len_isize.checked_add(offset).ok_or("Invalid offset")?,
        _ => return Err("Invalid whence"),
    };
    if new_offset < 0 {
        return Err("Invalid offset");
    }
    let new_usize = new_offset as usize;
    if new_usize > fs::MAX_FILE_SIZE {
        return Err("Offset exceeds max file size");
    }
    Ok(new_usize)
}

pub struct FdTable {
    fds: BTreeMap<usize, FileDescriptor>,
}

impl FdTable {
    pub const fn new() -> Self {
        Self { fds: BTreeMap::new() }
    }

    pub fn is_empty(&self) -> bool {
        self.fds.is_empty()
    }

    pub fn open_count(&self) -> usize {
        self.fds.len()
    }

    pub fn has_free_fd(&self) -> bool {
        self.fds.len() < MAX_FDS_PER_PROCESS - 3
    }

    pub fn get(&self, fd: usize) -> Option<&FileDescriptor> {
        self.fds.get(&fd)
    }

    pub fn get_mut(&mut self, fd: usize) -> Option<&mut FileDescriptor> {
        self.fds.get_mut(&fd)
    }

    /// Reserves fds 0..=2 for per-process stdio and inserts a descriptor at fd >= 3.
    pub fn alloc_and_insert(&mut self, path: &str, flags: u32, seeded: bool) -> Result<usize, &'static str> {
        // Reserve fds 0..=2 for per-process stdio (stdin/stdout/stderr) so
        // opened file descriptors never collide with seeded stdio capabilities.
        let fd = (3..MAX_FDS_PER_PROCESS)
            .find(|candidate| !self.fds.contains_key(candidate))
            .ok_or("No free fd")?;

        self.fds.insert(
            fd,
            FileDescriptor {
                fd,
                path: path.to_string(),
                offset: 0,
                flags,
                ref_count: 1,
                seeded,
            },
        );
        Ok(fd)
    }

    pub fn take_fd(&mut self, fd: usize) -> Result<FileDescriptor, &'static str> {
        if fd < 3 || fd >= MAX_FDS_PER_PROCESS {
            return Err("Invalid fd");
        }
        self.fds.remove(&fd).ok_or("Invalid fd")
    }

    pub fn open(&mut self, path: &str, flags: u32) -> Result<usize, &'static str> {
        if !self.has_free_fd() {
            return Err("No free fd");
        }
        let seeded = probe_or_create_path(path, flags)?;
        self.alloc_and_insert(path, flags, seeded)
    }

    pub fn close(&mut self, fd: usize) -> Result<(), &'static str> {
        self.take_fd(fd).map(|_| ())
    }

    pub fn read(&mut self, fd: usize, buf: &mut [u8]) -> Result<usize, &'static str> {
        let (path, offset, seeded) = {
            let desc = self.get(fd).ok_or("Invalid fd")?;
            if !can_read(desc.flags) {
                return Err("Bad fd flags for reading");
            }
            (desc.path.clone(), desc.offset, desc.seeded)
        };
        let len = vfs_read_chunk(&path, seeded, offset, buf)?;
        if let Some(desc) = self.get_mut(fd) {
            desc.offset = desc.offset.saturating_add(len);
        }
        Ok(len)
    }

    pub fn write(&mut self, fd: usize, buf: &[u8]) -> Result<usize, &'static str> {
        let (path, offset) = {
            let desc = self.get(fd).ok_or("Invalid fd")?;
            if !can_write(desc.flags) {
                return Err("Bad fd flags for writing");
            }
            (desc.path.clone(), desc.offset)
        };
        let len = fs::write_file_chunk(&path, offset, buf)?;
        if let Some(desc) = self.get_mut(fd) {
            desc.offset = desc.offset.saturating_add(len);
        }
        Ok(len)
    }

    pub fn lseek(&mut self, fd: usize, offset: isize, whence: u32) -> Result<usize, &'static str> {
        let (path, cur_offset, seeded) = {
            let desc = self.get(fd).ok_or("Invalid fd")?;
            (desc.path.clone(), desc.offset, desc.seeded)
        };
        let content_len = vfs_file_size(&path, seeded)?;
        let new_offset = compute_seek_offset(cur_offset, content_len, offset, whence)?;
        let desc = self.get_mut(fd).ok_or("Invalid fd")?;
        desc.offset = new_offset;
        Ok(desc.offset)
    }
}

/// Per-process file descriptor table registry.
///
/// Lock discipline: `PROCESS_FD_TABLES` is an `IrqMutex` leaf lock (`IF=0`,
/// `irq_locks_held() > 0`). NEVER hold this lock across `crate::fs::*` calls
/// because `VFS` is a `SleepMutex` requiring `IF=1` and `irq_locks_held() == 0`.
pub static PROCESS_FD_TABLES: IrqMutex<BTreeMap<u64, FdTable>> = IrqMutex::new(BTreeMap::new());

/// Opens `path` for `pid`, performing VFS probing/creation outside `PROCESS_FD_TABLES`.
pub fn open_for_pid(pid: u64, path: &str, flags: u32) -> Result<usize, &'static str> {
    {
        let mut tables = PROCESS_FD_TABLES.lock();
        if let Some(table) = tables.get(&pid) {
            if !table.has_free_fd() {
                return Err("No free fd");
            }
        } else {
            if tables.len() >= MAX_PROCESS_FD_TABLES {
                tables.retain(|_, t| !t.is_empty());
            }
            if tables.len() >= MAX_PROCESS_FD_TABLES {
                return Err("Too many open process tables");
            }
        }
    }

    let seeded = probe_or_create_path(path, flags)?;

    let mut tables = PROCESS_FD_TABLES.lock();
    if !tables.contains_key(&pid) {
        if tables.len() >= MAX_PROCESS_FD_TABLES {
            tables.retain(|_, t| !t.is_empty());
        }
        if tables.len() >= MAX_PROCESS_FD_TABLES {
            return Err("Too many open process tables");
        }
    }
    let table = tables.entry(pid).or_insert_with(FdTable::new);
    table.alloc_and_insert(path, flags, seeded)
}

/// Reads from `fd` in `pid`'s FD table without holding `PROCESS_FD_TABLES` across VFS I/O.
pub fn read_for_pid(pid: u64, fd: usize, buf: &mut [u8]) -> Result<usize, &'static str> {
    let (path, offset, flags, seeded) = {
        let tables = PROCESS_FD_TABLES.lock();
        let table = tables.get(&pid).ok_or("Invalid fd")?;
        let desc = table.get(fd).ok_or("Invalid fd")?;
        if !can_read(desc.flags) {
            return Err("Bad fd flags for reading");
        }
        (desc.path.clone(), desc.offset, desc.flags, desc.seeded)
    };

    let len = vfs_read_chunk(&path, seeded, offset, buf)?;

    if len > 0 {
        let mut tables = PROCESS_FD_TABLES.lock();
        if let Some(table) = tables.get_mut(&pid) {
            if let Some(desc) = table.get_mut(fd) {
                if desc.path == path && desc.flags == flags && desc.offset == offset {
                    desc.offset = desc.offset.saturating_add(len);
                }
            }
        }
    }
    Ok(len)
}

/// Writes to `fd` in `pid`'s FD table without holding `PROCESS_FD_TABLES` across VFS I/O.
pub fn write_for_pid(pid: u64, fd: usize, buf: &[u8]) -> Result<usize, &'static str> {
    let (path, offset, flags) = {
        let tables = PROCESS_FD_TABLES.lock();
        let table = tables.get(&pid).ok_or("Invalid fd")?;
        let desc = table.get(fd).ok_or("Invalid fd")?;
        if !can_write(desc.flags) {
            return Err("Bad fd flags for writing");
        }
        (desc.path.clone(), desc.offset, desc.flags)
    };

    let len = fs::write_file_chunk(&path, offset, buf)?;

    if len > 0 {
        let mut tables = PROCESS_FD_TABLES.lock();
        if let Some(table) = tables.get_mut(&pid) {
            if let Some(desc) = table.get_mut(fd) {
                if desc.path == path && desc.flags == flags && desc.offset == offset {
                    desc.offset = desc.offset.saturating_add(len);
                }
            }
        }
    }
    Ok(len)
}

/// Repositions `fd`'s offset in `pid`'s FD table without holding `PROCESS_FD_TABLES` across VFS queries.
pub fn lseek_for_pid(pid: u64, fd: usize, offset: isize, whence: u32) -> Result<usize, &'static str> {
    if whence != SEEK_SET && whence != SEEK_CUR && whence != SEEK_END {
        return Err("Invalid whence");
    }

    let (path, cur_offset, flags, seeded) = {
        let tables = PROCESS_FD_TABLES.lock();
        let table = tables.get(&pid).ok_or("Invalid fd")?;
        let desc = table.get(fd).ok_or("Invalid fd")?;
        (desc.path.clone(), desc.offset, desc.flags, desc.seeded)
    };

    let content_len = vfs_file_size(&path, seeded)?;
    let new_offset = compute_seek_offset(cur_offset, content_len, offset, whence)?;

    let mut tables = PROCESS_FD_TABLES.lock();
    let table = tables.get_mut(&pid).ok_or("Invalid fd")?;
    let desc = table.get_mut(fd).ok_or("Invalid fd")?;
    if desc.path != path || desc.flags != flags {
        return Err("Invalid fd");
    }
    desc.offset = new_offset;
    Ok(desc.offset)
}

/// Closes `fd` for `pid`, removing the process table entry if it becomes empty.
pub fn close_for_pid(pid: u64, fd: usize) -> Result<(), &'static str> {
    let mut removed_desc: Option<FileDescriptor> = None;
    let mut removed_table: Option<FdTable> = None;
    let res = {
        let mut tables = PROCESS_FD_TABLES.lock();
        match tables.get_mut(&pid) {
            Some(table) => match table.take_fd(fd) {
                Ok(desc) => {
                    removed_desc = Some(desc);
                    if table.is_empty() {
                        removed_table = tables.remove(&pid);
                    }
                    Ok(())
                }
                Err(e) => Err(e),
            },
            None => Err("Invalid fd"),
        }
    };
    drop(removed_desc);
    drop(removed_table);
    res
}

/// Drops the entire FD table for `pid` when a process exits or is destroyed.
pub fn cleanup_process_fds(pid: u64) {
    let removed = {
        let mut tables = PROCESS_FD_TABLES.lock();
        tables.remove(&pid)
    };
    drop(removed);
}

/// Returns the number of currently open FDs for `pid`.
pub fn process_fd_count(pid: u64) -> usize {
    PROCESS_FD_TABLES.lock().get(&pid).map_or(0, FdTable::open_count)
}

/// Returns whether `pid` currently has an entry in `PROCESS_FD_TABLES`.
pub fn has_process_fd_table(pid: u64) -> bool {
    PROCESS_FD_TABLES.lock().contains_key(&pid)
}
