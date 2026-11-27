//! L9 Security Memory: Güvenli syscall bellek erişimi ve SMAP koruması.
//!
//! Kullanıcı alanından gelen tüm işaretçiler sayfa tablosu üzerinden doğrulanır ve
//! fiili okuma/yazma işlemleri yalnızca [`SmapGuard`] (`stac`/`clac`) penceresi
//! içinde yapılır:
//!   - `copy_from_user` / `copy_from_user_vec` → doğrulanmış kopya (okuma)
//!   - `copy_to_user`                          → doğrulanmış kopya (yazma)
//!   - `read_user_cstr`                        → sayfa-sayfa NUL sonlandırmalı okuma
//!   - `check_user_read_range` / `check_user_write_range` → aralık ön-doğrulaması
//!
//! NOT: `memory::PHYS_OFFSET` ve `x86_64`'ün `VirtAddr`/`Page` API'sine dayanır.

use x86_64::registers::control::Cr3;
use x86_64::structures::paging::{Page, PageTable, PageTableFlags};
use x86_64::VirtAddr;

/// Kullanıcı adres alanı üst sınırı: 0x0000_0000_8000_0000
/// (x86_64'ün 48-bit sanal adres alanının yarısı).
const USER_ADDR_LIMIT: u64 = 0x0000_0000_8000_0000;

// ---------------------------------------------------------------------------
// Sayfa tablosu yürüyücüsü (salt-okunur)
// ---------------------------------------------------------------------------

/// Aktif L4 tablosunun sanal adresini döndürür.
fn active_l4() -> *const PageTable {
    let (l4_frame, _) = Cr3::read();
    let phys = l4_frame.start_address().as_u64();
    let phys_offset = unsafe { crate::memory::PHYS_OFFSET };
    VirtAddr::new(phys_offset.wrapping_add(phys)).as_ptr()
}

/// Sayfa tablosunu P4'ten P1'e yürüyerek son girdinin bayraklarını döndürür.
/// Zincirde herhangi bir seviye PRESENT değilse `None`.
fn walk_page(page: Page) -> Option<PageTableFlags> {
    let l4 = unsafe { &*active_l4() };
    let p4 = &l4[page.p4_index()];
    if !p4.flags().contains(PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE) {
        return None;
    }
    let p3 = unsafe { &*VirtAddr::new(crate::memory::PHYS_OFFSET.wrapping_add(p4.addr().as_u64())).as_ptr::<PageTable>() };
    let p3e = &p3[page.p3_index()];
    if !p3e.flags().contains(PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE)
        || p3e.flags().contains(PageTableFlags::HUGE_PAGE) {
        return None;
    }
    let p2 = unsafe { &*VirtAddr::new(crate::memory::PHYS_OFFSET.wrapping_add(p3e.addr().as_u64())).as_ptr::<PageTable>() };
    let p2e = &p2[page.p2_index()];
    if !p2e.flags().contains(PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE)
        || p2e.flags().contains(PageTableFlags::HUGE_PAGE) {
        return None;
    }
    let p1 = unsafe { &*VirtAddr::new(crate::memory::PHYS_OFFSET.wrapping_add(p2e.addr().as_u64())).as_ptr::<PageTable>() };
    let p1e = &p1[page.p1_index()];
    if !p1e.flags().contains(PageTableFlags::PRESENT) {
        return None;
    }
    let mut flags = p1e.flags();
    if !p4.flags().contains(PageTableFlags::WRITABLE)
        || !p3e.flags().contains(PageTableFlags::WRITABLE)
        || !p2e.flags().contains(PageTableFlags::WRITABLE) {
        flags.remove(PageTableFlags::WRITABLE);
    }
    Some(flags)
}

/// Sayfa, kullanıcı modundan okunabilir mi?
fn page_is_user_accessible(page: Page) -> bool {
    walk_page(page)
        .map(|f| f.contains(PageTableFlags::USER_ACCESSIBLE))
        .unwrap_or(false)
}

/// Sayfa, kullanıcı modundan yazılabilir mi?
fn page_is_user_writable(page: Page) -> bool {
    walk_page(page)
        .map(|f| {
            f.contains(PageTableFlags::WRITABLE) && f.contains(PageTableFlags::USER_ACCESSIBLE)
        })
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Doğrulama çekirdeği
// ---------------------------------------------------------------------------

fn check_user_range(ptr: u64, len: usize) -> Result<(), &'static str> {
    // 1. Pointer null olmamalı ve kullanıcı adres alanında olmalı.
    if ptr == 0 {
        return Err("null pointer");
    }
    if ptr < crate::memory::USER_ADDR_BASE || ptr >= USER_ADDR_LIMIT {
        return Err("address outside user space");
    }

    // 2. Aralık kullanıcı alanında bitmeli (overflow taşması kontrolü).
    let end = ptr
        .checked_add(len as u64)
        .ok_or("address range overflow")?;
    if end > USER_ADDR_LIMIT {
        return Err("address range outside user space");
    }

    // 3. Erişilen her sayfa user-accessible olmalı.
    let start_page = Page::containing_address(VirtAddr::new(ptr));
    let end_page = Page::containing_address(VirtAddr::new(end - 1));
    for page in Page::range_inclusive(start_page, end_page) {
        if !page_is_user_accessible(page) {
            return Err("page not user-accessible");
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// SMAP (Supervisor Mode Access Prevention) RAII penceresi
// ---------------------------------------------------------------------------

/// `RFLAGS.AC` (bit 18) bayrağının şu anda kurulu olup olmadığını döndürür.
#[inline(always)]
pub fn is_ac_set() -> bool {
    x86_64::registers::rflags::read()
        .contains(x86_64::registers::rflags::RFlags::ALIGNMENT_CHECK)
}

/// SMAP etkin CPU'larda yalnızca kullanıcı bellek kopyalama penceresi boyunca
/// `stac` (`AC=1`) açan ve çıkışta (erken dönüş / panik dahil) `clac` (`AC=0`)
/// garanti eden RAII koruyucusu.
///
/// İç içe kullanıma güvenlidir: `enter()` sırasında `RFLAGS.AC` zaten 1 ise
/// iç koruyucu no-op olur ve dış koruyucunun penceresini erken kapatmaz.
pub struct SmapGuard {
    active: bool,
}

impl SmapGuard {
    /// Donanım SMAP etkinse ve `RFLAGS.AC` henüz 0 ise `stac` çalıştırır.
    #[inline]
    pub fn enter() -> Self {
        if !crate::memory::smap_enabled() || is_ac_set() {
            return Self { active: false };
        }
        unsafe {
            core::arch::asm!("stac", options(nostack));
        }
        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
        Self { active: true }
    }
}

impl Drop for SmapGuard {
    #[inline]
    fn drop(&mut self) {
        if self.active {
            core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
            if crate::memory::smap_enabled() {
                unsafe {
                    core::arch::asm!("clac", options(nostack));
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Genel API
// ---------------------------------------------------------------------------

/// `[user_ptr, user_ptr + len)` aralığının kullanıcı alanından okunabilir
/// olduğunu sayfa tablosu üzerinden doğrular (`len == 0` için geçer).
pub fn check_user_read_range(user_ptr: u64, len: usize) -> Result<(), &'static str> {
    if len == 0 {
        return Ok(());
    }
    check_user_range(user_ptr, len)
}

/// `[user_ptr, user_ptr + len)` aralığının kullanıcı alanına yazılabilir
/// olduğunu (`USER_ACCESSIBLE` + tüm seviyelerde `WRITABLE`) doğrular.
pub fn check_user_write_range(user_ptr: u64, len: usize) -> Result<(), &'static str> {
    if len == 0 {
        return Ok(());
    }
    check_user_range(user_ptr, len)?;
    let start_page = Page::containing_address(VirtAddr::new(user_ptr));
    let end_page = Page::containing_address(VirtAddr::new(user_ptr + (len as u64) - 1));
    for page in Page::range_inclusive(start_page, end_page) {
        if !page_is_user_writable(page) {
            return Err("page not user-writable");
        }
    }
    Ok(())
}

/// Kullanıcı alanından `dst.len()` baytı doğrulanmış ve SMAP-korumalı şekilde kopyalar.
pub fn copy_from_user(user_ptr: u64, dst: &mut [u8]) -> Result<(), &'static str> {
    if dst.is_empty() {
        return Ok(());
    }
    check_user_read_range(user_ptr, dst.len())?;
    let _guard = SmapGuard::enter();
    let src = unsafe { core::slice::from_raw_parts(user_ptr as *const u8, dst.len()) };
    dst.copy_from_slice(src);
    Ok(())
}

/// Kullanıcı alanından en fazla `max_len` baytı yeni bir `Vec<u8>` içine kopyalar.
/// `len > max_len` ise OOM DoS'a karşı tahsisat yapmadan reddeder.
pub fn copy_from_user_vec(
    user_ptr: u64,
    len: usize,
    max_len: usize,
) -> Result<alloc::vec::Vec<u8>, &'static str> {
    if len > max_len {
        return Err("buffer length exceeds maximum");
    }
    if len == 0 {
        return Ok(alloc::vec::Vec::new());
    }
    check_user_read_range(user_ptr, len)?;
    let mut out = alloc::vec![0u8; len];
    {
        let _guard = SmapGuard::enter();
        let src = unsafe { core::slice::from_raw_parts(user_ptr as *const u8, len) };
        out.copy_from_slice(src);
    }
    Ok(out)
}

/// Çekirdek tamponundan `src.len()` baytı doğrulanmış ve SMAP-korumalı kullanıcı adresine kopyalar.
pub fn copy_to_user(user_ptr: u64, src: &[u8]) -> Result<(), &'static str> {
    if src.is_empty() {
        return Ok(());
    }
    check_user_write_range(user_ptr, src.len())?;
    let _guard = SmapGuard::enter();
    let dst = unsafe { core::slice::from_raw_parts_mut(user_ptr as *mut u8, src.len()) };
    dst.copy_from_slice(src);
    Ok(())
}

/// NUL sonlandırıcılı bir kullanıcı dizgesini sayfa sayfa doğrulayarak okur.
///
/// `check_user_read_range(ptr, max_len)`'den farklı olarak `max_len` baytın tamamının
/// eşlenmiş olmasını gerektirmez: ilk NUL baytında durur, böylece sayfa sonuna
/// yakın kısa dizgeler sonraki eşlenmemiş sayfa yüzünden hatalı EFAULT almaz.
pub fn read_user_cstr(user_ptr: u64, max_len: usize) -> Result<alloc::string::String, &'static str> {
    if max_len == 0 {
        return Err("max_len is zero");
    }
    if user_ptr == 0 {
        return Err("null pointer");
    }
    if user_ptr < crate::memory::USER_ADDR_BASE || user_ptr >= USER_ADDR_LIMIT {
        return Err("address outside user space");
    }

    let mut out = alloc::vec::Vec::new();
    let mut cur = user_ptr;
    let mut bytes_read = 0usize;
    let mut tmp = [0u8; 256];

    while bytes_read < max_len {
        if cur >= USER_ADDR_LIMIT {
            return Err("address range outside user space");
        }
        let page = Page::containing_address(VirtAddr::new(cur));
        if !page_is_user_accessible(page) {
            return Err("page not user-accessible");
        }

        let page_off = (cur & 0xFFF) as usize;
        let page_rem = 4096 - page_off;
        let step = page_rem.min(max_len - bytes_read).min(tmp.len());

        {
            let _guard = SmapGuard::enter();
            let slice = unsafe { core::slice::from_raw_parts(cur as *const u8, step) };
            tmp[..step].copy_from_slice(slice);
        }

        if let Some(nul_idx) = tmp[..step].iter().position(|&b| b == 0) {
            out.extend_from_slice(&tmp[..nul_idx]);
            return alloc::string::String::from_utf8(out).map_err(|_| "invalid utf-8");
        }

        out.extend_from_slice(&tmp[..step]);
        bytes_read += step;
        cur = cur.checked_add(step as u64).ok_or("address range overflow")?;
    }

    Err("unterminated user string")
}

/// L9 demo: çeşitli pointer senaryolarının doğrulama sonuçlarını yazdırır.
pub fn demo() {
    let mut buf = [0u8; 8];
    crate::serial_println!("[SECMEM] -- copy_from_user / copy_to_user demo --");
    crate::serial_println!("[SECMEM] NULL                 -> {:?}", copy_from_user(0, &mut buf));
    crate::serial_println!("[SECMEM] kernel addr          -> {:?}", copy_from_user(0xffff_ffff_8000_0000, &mut buf));
    crate::serial_println!("[SECMEM] overflow (len=MAX)   -> {:?}", copy_from_user_vec(0x4000, usize::MAX, usize::MAX));
    crate::serial_println!("[SECMEM] unmapped user addr   -> {:?}", copy_from_user(0x5000_0000, &mut buf));
    crate::serial_println!("[SECMEM] kernel-mapped 0x1000 -> {:?}", copy_from_user(0x1000, &mut buf));
    crate::serial_println!("[SECMEM] zero len (0x4000)    -> {:?}", copy_from_user(0x4000, &mut []));
    crate::serial_println!("[SECMEM] NULL write           -> {:?}", copy_to_user(0, &buf));
    crate::serial_println!("[SECMEM] unmapped write       -> {:?}", copy_to_user(0x5000_0000, &buf));
}
