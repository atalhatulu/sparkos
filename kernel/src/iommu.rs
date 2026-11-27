//! Intel VT-d / IOMMU Driver for SparkOS (Faz 29)
//!
//! Handles ACPI DMAR discovery, MMIO register inspection, root/context table
//! configuration, second-level page-table generation, cache invalidation and
//! hardware DMA translation activation (Translation Enable - TE).

use alloc::vec::Vec;
use x86_64::structures::paging::PhysFrame;
use x86_64::PhysAddr;
use crate::sync::IrqMutex;

pub const VER_REG: u64    = 0x00; // Version (32-bit)
pub const CAP_REG: u64    = 0x08; // Capability (64-bit)
pub const ECAP_REG: u64   = 0x10; // Extended Capability (64-bit)
pub const GCMD_REG: u64   = 0x18; // Global Command (32-bit)
pub const GSTS_REG: u64   = 0x1C; // Global Status (32-bit)
pub const RTADDR_REG: u64 = 0x20; // Root Table Address (64-bit)
pub const CCMD_REG: u64   = 0x28; // Context Command (64-bit)
pub const FSTS_REG: u64   = 0x34; // Fault Status Register (32-bit)
pub const FECTL_REG: u64  = 0x38; // Fault Event Control (32-bit)
pub const FEDATA_REG: u64 = 0x3C; // Fault Event Data (32-bit)
pub const FEADDR_REG: u64 = 0x40; // Fault Event Address (32-bit)

// Global Command / Status Bit Definitions (VT-d Spec §10.4.4 & §10.4.5)
pub const GCMD_SRTP: u32 = 1 << 30; // Set Root Table Pointer
pub const GCMD_TE: u32   = 1 << 31; // Translation Enable
pub const GSTS_RTPS: u32 = 1 << 30; // Root Table Pointer Status
pub const GSTS_TES: u32  = 1 << 31; // Translation Enable Status

// Second-Level Page Table Permission Bits (VT-d Spec §9.8)
pub const IOMMU_PTE_READ: u64  = 1 << 0;
pub const IOMMU_PTE_WRITE: u64 = 1 << 1;

#[derive(Debug, Clone)]
pub struct IommuCapabilities {
    pub version_major: u32,
    pub version_minor: u32,
    pub raw_cap: u64,
    pub raw_ecap: u64,
    pub raw_gsts: u32,
    pub num_domains_code: u8,
    pub num_domains: u32,
    pub caching_mode: bool,
    pub sagaw_raw: u8,
    pub supports_39bit_agaw: bool,
    pub supports_48bit_agaw: bool,
    pub raw_mgaw_field: u8,
    pub mgaw: u8,
    pub interrupt_remapping: bool,
    pub pass_through: bool,
    pub queued_invalidation: bool,
}

// -----------------------------------------------------------------------------
// Root Table & Context Table Data Structures (VT-d Spec §9.1 & §9.3)
// -----------------------------------------------------------------------------

/// 16-byte Root Table Entry (256 entries per 4KB Root Table, 1 entry per PCI Bus).
#[repr(C, align(16))]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct RootEntry {
    pub lower: u64,
    pub upper: u64,
}

impl RootEntry {
    pub fn set_context_table(&mut self, context_table_phys: u64) {
        // lower: Present(bit 0) = 1, CTP(bits 12..63) = 4KB aligned physical address
        self.lower = (context_table_phys & !0xFFF) | 1;
        self.upper = 0;
    }

    pub fn is_present(&self) -> bool {
        (self.lower & 1) != 0
    }

    pub fn context_table_phys(&self) -> u64 {
        self.lower & !0xFFF
    }
}

/// 16-byte Context Table Entry (256 entries per 4KB Context Table, 1 entry per Dev/Func on Bus).
#[repr(C, align(16))]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct ContextEntry {
    pub lower: u64,
    pub upper: u64,
}

impl ContextEntry {
    /// Configures second-level translation for a device domain.
    /// - `pml4_phys`: 4KB page aligned physical address of the 2nd-level page table root.
    /// - `domain_id`: 16-bit identifier for the hardware domain.
    /// - `aw_code`: Address width code (010b = 2 for 48-bit 4-level paging).
    pub fn set_second_level_paging(&mut self, pml4_phys: u64, domain_id: u16, aw_code: u8) {
        // lower: Present(1) | TranslationType(00b: SL-only) | SLPTPTR(bits 12..63)
        self.lower = (pml4_phys & !0xFFF) | 1;
        // upper: AW(bits 0..2) | DID(bits 8..23)
        self.upper = ((aw_code as u64) & 0x7) | (((domain_id as u64) & 0xFFFF) << 8);
    }

    pub fn is_present(&self) -> bool {
        (self.lower & 1) != 0
    }

    pub fn slptptr(&self) -> u64 {
        self.lower & !0xFFF
    }

    pub fn domain_id(&self) -> u16 {
        ((self.upper >> 8) & 0xFFFF) as u16
    }

    pub fn address_width_code(&self) -> u8 {
        (self.upper & 0x7) as u8
    }
}

// -----------------------------------------------------------------------------
// MMIO Register Accessors (Uncached Volatile)
// -----------------------------------------------------------------------------

/// Reads a 32-bit MMIO register from an IOMMU unit (uncached).
pub unsafe fn read_iommu_reg32(base_phys: u64, offset: u64) -> u32 {
    let virt = crate::memory::PHYS_OFFSET + base_phys + offset;
    core::ptr::read_volatile(virt as *const u32)
}

/// Reads a 64-bit MMIO register from an IOMMU unit (uncached).
pub unsafe fn read_iommu_reg64(base_phys: u64, offset: u64) -> u64 {
    let virt = crate::memory::PHYS_OFFSET + base_phys + offset;
    core::ptr::read_volatile(virt as *const u64)
}

/// Writes a 32-bit MMIO register to an IOMMU unit (uncached).
pub unsafe fn write_iommu_reg32(base_phys: u64, offset: u64, val: u32) {
    let virt = crate::memory::PHYS_OFFSET + base_phys + offset;
    core::ptr::write_volatile(virt as *mut u32, val);
}

/// Writes a 64-bit MMIO register to an IOMMU unit (uncached).
pub unsafe fn write_iommu_reg64(base_phys: u64, offset: u64, val: u64) {
    let virt = crate::memory::PHYS_OFFSET + base_phys + offset;
    core::ptr::write_volatile(virt as *mut u64, val);
}

// -----------------------------------------------------------------------------
// IOMMU Probe & Root/Context Table Initialization (Faz 29 Adım 3 & 4b)
// -----------------------------------------------------------------------------

/// Checks whether a given BDF (bus, slot, func) is covered by the DRHD unit according to VT-d spec §8.3.
pub fn is_bdf_covered_by_iommu(bus: u8, slot: u8, func: u8) -> Result<(), &'static str> {
    let dmar = crate::acpi::get_dmar().ok_or("No DMAR table found")?;
    if dmar.drhd_units.is_empty() {
        return Err("No DRHD units found");
    }
    let drhd = &dmar.drhd_units[0];
    if drhd.include_all_devices {
        return Ok(());
    }
    if drhd.scoped_devices.contains(&(bus, slot, func)) {
        return Ok(());
    }
    Err("BDF not present in DRHD scope (IncludeAll is false)")
}

const IOMMU_SLPT_PRESENT_MASK: u64 = IOMMU_PTE_READ | IOMMU_PTE_WRITE;
const IOMMU_MAX_48BIT_ADDR: u64 = 1u64 << 48;
const IOMMU_POLL_TIMEOUT: usize = 100_000;

/// Active Intel VT-d IOMMU unit and Domain 1 SLPT state.
#[derive(Debug, Clone, Copy)]
pub struct IommuState {
    pub base_phys: u64,
    pub iro_offset: u64,
    pub fro_offset: u64,
    pub caching_mode: bool,
    pub te_active: bool,
    pub domain1_pml4: Option<u64>,
    pub target_bdf: (u8, u8, u8),
    pub num_fault_records: u16,
}

impl IommuState {
    pub const fn empty() -> Self {
        Self {
            base_phys: 0,
            iro_offset: 0,
            fro_offset: 0,
            caching_mode: false,
            te_active: false,
            domain1_pml4: None,
            target_bdf: (0, 2, 0),
            num_fault_records: 0,
        }
    }
}

/// Level 3 IRQ-safe IOMMU state lock (ordered strictly before `USER_FRAME_ALLOC`
/// and never nested with `DMA_REGIONS` or `SERIAL`).
pub static IOMMU_STATE: IrqMutex<IommuState> = IrqMutex::new(IommuState::empty());

/// Returns a snapshot of the active IOMMU state.
pub fn get_iommu_state() -> IommuState {
    *IOMMU_STATE.lock()
}

/// Returns true if Domain 1 SLPT is currently initialized.
pub fn has_domain1_slpt() -> bool {
    IOMMU_STATE.lock().domain1_pml4.is_some()
}

/// Probes the IOMMU unit, builds Root/Context tables, executes invalidations,
/// and enables Hardware DMA Translation (Translation Enable - TE).
pub fn probe_and_setup_iommu() -> Option<IommuCapabilities> {
    let dmar = crate::acpi::get_dmar()?;
    if dmar.drhd_units.is_empty() {
        crate::serial_println!("[IOMMU] No DRHD units found in DMAR table.");
        return None;
    }

    let first_drhd = &dmar.drhd_units[0];
    let base_phys = first_drhd.register_base_addr;

    // 1. Dynamically discover target RTL8139 BDF (fallback (0, 2, 0) only if absent)
    let pci_devices = crate::pci::scan_pci();
    let rtl8139_dev = pci_devices
        .iter()
        .find(|d| d.vendor_id == 0x10EC && d.device_id == 0x8139);

    let target_bdf = if let Some(dev) = rtl8139_dev {
        match is_bdf_covered_by_iommu(dev.bus, dev.slot, dev.func) {
            Ok(()) => {
                crate::serial_println!(
                    "[IOMMU] BDF Verification: RTL8139 (Bus {}, Slot {}, Func {}) is STRICTLY covered by DRHD at 0x{:08X} (IncludeAll: {})",
                    dev.bus, dev.slot, dev.func, base_phys, first_drhd.include_all_devices
                );
            }
            Err(reason) => {
                crate::serial_println!(
                    "[IOMMU] SPEC_VIOLATION_GUARD: RTL8139 (Bus {}, Slot {}, Func {}) -> {}",
                    dev.bus, dev.slot, dev.func, reason
                );
                crate::serial_println!(
                    "[IOMMU] [KNOWN_QEMU_LIMITATION] QEMU ACPI DMAR builder omits legacy PCI endpoints from DRHD scope when on pcie.0 without PCIe root port."
                );
            }
        }
        (dev.bus, dev.slot, dev.func)
    } else {
        crate::serial_println!(
            "[IOMMU] RTL8139 PCI device not found in PCI bus scan; using fallback BDF (0, 2, 0)."
        );
        (0, 2, 0)
    };

    // Critical Security Note: Note IOAPIC (Bus 255) presence for interrupt remapping (not DMA)
    if first_drhd.scoped_devices.iter().any(|&(b, _, _)| b == 255) {
        crate::serial_println!(
            "[IOMMU] Security Note: Bus 255 IOAPIC is present in DRHD scope for Interrupt Remapping (non-DMA)."
        );
    }

    // 2. Read MMIO Registers
    unsafe {
        let ver = read_iommu_reg32(base_phys, VER_REG);
        let cap = read_iommu_reg64(base_phys, CAP_REG);
        let ecap = read_iommu_reg64(base_phys, ECAP_REG);
        let gsts = read_iommu_reg32(base_phys, GSTS_REG);

        let ver_major = (ver >> 4) & 0xF;
        let ver_minor = ver & 0xF;

        let nd_code = (cap & 0x7) as u8;
        let num_domains = match nd_code {
            0 => 16,
            1 => 64,
            2 => 256,
            3 => 1024,
            4 => 4096,
            5 => 16384,
            6 => 65536,
            _ => 16,
        };

        let cm = (cap & (1 << 7)) != 0;
        let sagaw = ((cap >> 8) & 0x1F) as u8;
        let supports_39 = (sagaw & 0x2) != 0; // bit 1: 39-bit (3-level)
        let supports_48 = (sagaw & 0x4) != 0; // bit 2: 48-bit (4-level)

        // VT-d Spec §10.4.2: MGAW bits 16..21 encoded as (MGAW - 1).
        let raw_mgaw_field = ((cap >> 16) & 0x3F) as u8;
        let mgaw = raw_mgaw_field + 1;
        let fro_offset = (((cap >> 24) & 0x3FF) * 16) as u64;
        let num_fault_records = (((cap >> 40) & 0xFF) as u16) + 1;
        let iro_offset = (((ecap >> 8) & 0x3FF) * 16) as u64;

        let ir = (ecap & (1 << 3)) != 0;
        let pt = (ecap & (1 << 6)) != 0;
        let qi = (ecap & (1 << 1)) != 0;

        crate::serial_println!(
            "[IOMMU] MMIO Base: 0x{:08X}, Version {}.{}",
            base_phys, ver_major, ver_minor
        );
        crate::serial_println!("[IOMMU] CAP Reg: 0x{:016X}", cap);
        crate::serial_println!("        - Number of Domains: {} (ND code: {})", num_domains, nd_code);
        crate::serial_println!(
            "        - Caching Mode (CM): {} (Explicit invalidation on update: {})",
            cm, cm
        );
        crate::serial_println!(
            "        - SAGAW: 0x{:02X} -> 39-bit (3-level): {}, 48-bit (4-level): {}",
            sagaw, supports_39, supports_48
        );
        crate::serial_println!(
            "        - Maximum Guest Address Width (MGAW): {} bits (raw_field: 0x{:02X}, formula: raw + 1)",
            mgaw, raw_mgaw_field
        );
        crate::serial_println!("[IOMMU] ECAP Reg: 0x{:016X}", ecap);
        crate::serial_println!("        - Interrupt Remapping (IR): {}", ir);
        crate::serial_println!("        - Pass-Through (PT): {}", pt);
        crate::serial_println!("        - Queued Invalidation (QI): {}", qi);
        crate::serial_println!(
            "[IOMMU] GSTS Reg: 0x{:08X} (TES Translation Enable: {})",
            gsts,
            (gsts & GSTS_TES) != 0
        );

        {
            let mut state = IOMMU_STATE.lock();
            *state = IommuState {
                base_phys,
                iro_offset,
                fro_offset,
                caching_mode: cm,
                te_active: false,
                domain1_pml4: None,
                target_bdf,
                num_fault_records,
            };
        }

        // 3. Build Root Table, Context Table and 2nd-Level Page Table
        let Some(root_table_phys) = build_iommu_tables(target_bdf) else {
            crate::serial_println!("[IOMMU] ERROR: Failed to allocate IOMMU translation tables.");
            *IOMMU_STATE.lock() = IommuState::empty();
            return None;
        };

        crate::serial_println!(
            "[IOMMU] Root Table successfully created at Phys 0x{:08X}",
            root_table_phys
        );

        // Program RTADDR_REG
        write_iommu_reg64(base_phys, RTADDR_REG, root_table_phys);
        crate::serial_println!("[IOMMU] Programmed RTADDR_REG = 0x{:08X}", root_table_phys);

        // Trigger SRTP (Set Root Table Pointer) command via GCMD_REG
        write_iommu_reg32(base_phys, GCMD_REG, GCMD_SRTP);
        crate::serial_println!("[IOMMU] Triggered GCMD_REG.SRTP (Set Root Table Pointer)");

        // Poll GSTS_REG until RTPS (bit 30) is set
        let mut timeout = IOMMU_POLL_TIMEOUT;
        while (read_iommu_reg32(base_phys, GSTS_REG) & GSTS_RTPS) == 0 && timeout > 0 {
            core::hint::spin_loop();
            timeout -= 1;
        }

        let gsts_after = read_iommu_reg32(base_phys, GSTS_REG);
        if (gsts_after & GSTS_RTPS) == 0 {
            crate::serial_println!("[IOMMU] WARNING: Timed out waiting for GSTS_RTPS!");
            free_iommu_tables(root_table_phys, target_bdf.0);
            return None;
        }
        crate::serial_println!(
            "[IOMMU] RTPS (Root Table Pointer Status) confirmed active (GSTS = 0x{:08X})",
            gsts_after
        );

        // 4. Controlled Translation Enable (TE) Activation Sequence
        if !activate_iommu_translation(base_phys, fro_offset, iro_offset, num_fault_records) {
            free_iommu_tables(root_table_phys, target_bdf.0);
            return None;
        }

        Some(IommuCapabilities {
            version_major: ver_major,
            version_minor: ver_minor,
            raw_cap: cap,
            raw_ecap: ecap,
            raw_gsts: gsts,
            num_domains_code: nd_code,
            num_domains,
            caching_mode: cm,
            sagaw_raw: sagaw,
            supports_39bit_agaw: supports_39,
            supports_48bit_agaw: supports_48,
            raw_mgaw_field,
            mgaw,
            interrupt_remapping: ir,
            pass_through: pt,
            queued_invalidation: qi,
        })
    }
}

/// Issues a VT-d global IOTLB invalidation with a bounded poll timeout.
pub unsafe fn invalidate_iotlb_global(base_phys: u64, iro_offset: u64) -> Result<(), &'static str> {
    if base_phys == 0 || iro_offset == 0 {
        return Ok(());
    }
    let iotlb_reg = iro_offset + 8; // IOTLB Invalidate Register (VT-d Spec §10.4.8)
    // IVT (bit 63) | IIRG=01b Global Invalidation (bits 61..60 = 01b) | Drain Reads/Writes
    let iotlb_val = (1u64 << 63) | (1u64 << 60) | (1u64 << 49) | (1u64 << 48);
    write_iommu_reg64(base_phys, iotlb_reg, iotlb_val);

    let mut iotlb_timeout = IOMMU_POLL_TIMEOUT;
    while (read_iommu_reg64(base_phys, iotlb_reg) & (1u64 << 63)) != 0 {
        if iotlb_timeout == 0 {
            return Err("IOMMU: IOTLB global invalidation timed out");
        }
        core::hint::spin_loop();
        iotlb_timeout -= 1;
    }
    Ok(())
}

/// Executes the controlled activation sequence for Translation Enable (TE).
unsafe fn activate_iommu_translation(
    base_phys: u64,
    fro_offset: u64,
    iro_offset: u64,
    num_fault_records: u16,
) -> bool {
    // 1. Configure Fault Reporting & Mask Fault IRQ (Polling mode)
    let fsts = read_iommu_reg32(base_phys, FSTS_REG);
    crate::serial_println!(
        "[IOMMU] Fault Status Register (FSTS): 0x{:08X}, FRO Offset: 0x{:04X}, NFR: {}",
        fsts, fro_offset, num_fault_records
    );

    // Mask Fault Interrupt in FECTL_REG (bit 31: Interrupt Mask)
    write_iommu_reg32(base_phys, FECTL_REG, 1 << 31);
    crate::serial_println!("[IOMMU] Masked Fault Interrupt in FECTL_REG (Polling mode active)");

    // 2. Context Cache Global Invalidation (CCMD_REG §10.4.6)
    // ICC (bit 63) | CIRG=01b Global Invalidation (bits 62..61 = 01b)
    let ccmd_val = (1u64 << 63) | (1u64 << 61);
    write_iommu_reg64(base_phys, CCMD_REG, ccmd_val);
    let mut ccmd_timeout = IOMMU_POLL_TIMEOUT;
    while (read_iommu_reg64(base_phys, CCMD_REG) & (1u64 << 63)) != 0 {
        if ccmd_timeout == 0 {
            crate::serial_println!("[IOMMU] FATAL: Context Cache Global Invalidation timed out!");
            return false;
        }
        core::hint::spin_loop();
        ccmd_timeout -= 1;
    }
    crate::serial_println!("[IOMMU] Context Cache Global Invalidation completed (CCMD.ICC = 0)");

    // 3. IOTLB Global Invalidation (ECAP_REG.IRO §10.4.8)
    if iro_offset != 0 {
        if let Err(err) = invalidate_iotlb_global(base_phys, iro_offset) {
            crate::serial_println!("[IOMMU] FATAL: {}", err);
            return false;
        }
        crate::serial_println!(
            "[IOMMU] IOTLB Global Invalidation completed at Offset 0x{:04X}",
            iro_offset + 8
        );
    }

    // 4. Activate Translation Enable (GCMD_REG.TE)
    write_iommu_reg32(base_phys, GCMD_REG, GCMD_SRTP | GCMD_TE);
    crate::serial_println!("[IOMMU] Set GCMD_REG.TE (Translation Enable)");

    let mut te_timeout = IOMMU_POLL_TIMEOUT;
    while (read_iommu_reg32(base_phys, GSTS_REG) & GSTS_TES) == 0 && te_timeout > 0 {
        core::hint::spin_loop();
        te_timeout -= 1;
    }

    let gsts_final = read_iommu_reg32(base_phys, GSTS_REG);
    if (gsts_final & GSTS_TES) != 0 {
        {
            IOMMU_STATE.lock().te_active = true;
        }
        crate::serial_println!(
            "[IOMMU] SUCCESS: Translation Enable (TE) is ACTIVE! (GSTS = 0x{:08X})",
            gsts_final
        );
        crate::serial_println!(
            "[IOMMU] Hardware DMA Isolation & Translation is now actively enforcing security policies!"
        );

        verify_iommu_fault_state_and_slpt_denial(base_phys, fro_offset, num_fault_records);
        true
    } else {
        crate::serial_println!("[IOMMU] FATAL: GSTS_TES did not set! Translation Enable timed out.");
        false
    }
}

/// Verifies live hardware fault registers (`FSTS_REG`, `FRCD` at `fro_offset`) and
/// checks that unmapped kernel physical address `0x0100_0000` is absent in Domain 1 SLPT.
/// Reads real hardware fault state without fabricating fault events, and W1C-clears
/// any genuine pending hardware fault bits (`FSTS` bits 0..1).
unsafe fn verify_iommu_fault_state_and_slpt_denial(
    base_phys: u64,
    fro_offset: u64,
    num_fault_records: u16,
) {
    crate::serial_println!("[IOMMU-VERIFY] === Verifying Hardware Fault State & SLPT Denial ===");

    // 1. Confirm unmapped kernel address 0x0100_0000 is absent from Domain 1 SLPT
    let unmapped_kernel_phys = 0x0100_0000u64;
    let mapped = lookup_iommu_dma_mapping(unmapped_kernel_phys);
    assert!(
        mapped.is_none(),
        "IOMMU security violation: unmapped kernel phys 0x{:08X} present in Domain 1 SLPT",
        unmapped_kernel_phys
    );
    crate::serial_println!(
        "[IOMMU-VERIFY] 1. Domain 1 SLPT Denial: Phys 0x{:08X} is unmapped (Present=false)",
        unmapped_kernel_phys
    );

    // 2. Read actual hardware FSTS_REG and FRCD registers
    let fsts = read_iommu_reg32(base_phys, FSTS_REG);
    let pfo = (fsts & (1 << 0)) != 0;
    let ppf = (fsts & (1 << 1)) != 0;
    let fri = ((fsts >> 8) & 0xFF) as u16;
    crate::serial_println!(
        "[IOMMU-VERIFY] 2. Hardware FSTS_REG: 0x{:08X} (PFO={}, PPF={}, FRI={}, NFR={})",
        fsts, pfo, ppf, fri, num_fault_records
    );

    if (fsts & 0x03) != 0 {
        for idx in 0..num_fault_records {
            let rec_offset = fro_offset + (idx as u64) * 16;
            let frcd_lower = read_iommu_reg64(base_phys, rec_offset);
            let frcd_upper = read_iommu_reg64(base_phys, rec_offset + 8);
            if (frcd_upper & (1u64 << 63)) != 0 {
                let fault_addr = frcd_lower & !0xFFF;
                let sid = (frcd_upper & 0xFFFF) as u16;
                let bus = (sid >> 8) as u8;
                let dev = ((sid >> 3) & 0x1F) as u8;
                let func = (sid & 0x07) as u8;
                let fault_reason = ((frcd_upper >> 32) & 0xFF) as u8;
                let is_read = (frcd_upper & (1u64 << 62)) != 0;
                crate::serial_println!(
                    "[IOMMU-VERIFY]    FRCD[{}]: FI=0x{:08X}, SID=0x{:04X} ({},{},{}), FR=0x{:02X}, Read={}",
                    idx, fault_addr, sid, bus, dev, func, fault_reason, is_read
                );
                // W1C clear FRCD.F (bit 63 of upper QWORD)
                write_iommu_reg64(base_phys, rec_offset + 8, 1u64 << 63);
            }
        }
        // W1C clear FSTS RW1CS status bits (PFO=bit0, AFO=bit2, IQE=bit4, ICE=bit5, ITE=bit6)
        write_iommu_reg32(base_phys, FSTS_REG, fsts & 0x7D);
        let fsts_cleared = read_iommu_reg32(base_phys, FSTS_REG);
        crate::serial_println!(
            "[IOMMU-VERIFY] 3. W1C Fault Clear complete: FSTS_REG is now 0x{:08X}",
            fsts_cleared
        );
    } else {
        if num_fault_records > 0 {
            let frcd0_lower = read_iommu_reg64(base_phys, fro_offset);
            let frcd0_upper = read_iommu_reg64(base_phys, fro_offset + 8);
            crate::serial_println!(
                "[IOMMU-VERIFY] 3. FRCD[0] clean: Lower=0x{:016X}, Upper=0x{:016X} (F={})",
                frcd0_lower,
                frcd0_upper,
                (frcd0_upper & (1u64 << 63)) != 0
            );
        }
        crate::serial_println!(
            "[IOMMU-VERIFY] === Hardware Fault State Clean & SLPT Denial Verified ==="
        );
    }
}

/// Allocates 4KB frames and sets up Root Table -> Context Table (`target_bdf.0`) ->
/// Second-Level PML4 Table for Domain 1 (`target_bdf`).
/// All other root/context entries remain Present=0 (Deny-All).
fn build_iommu_tables(target_bdf: (u8, u8, u8)) -> Option<u64> {
    let (bus, dev_slot, func) = target_bdf;
    if dev_slot >= 32 || func >= 8 {
        crate::serial_println!(
            "[IOMMU] ERROR: Invalid PCI BDF ({}, {}, {})",
            bus, dev_slot, func
        );
        return None;
    }

    // 1. Allocate 4KB Root Table (256 RootEntry)
    let root_frame = crate::memory::user_alloc_frame()?;
    let root_phys = root_frame.start_address().as_u64();
    let phys_offset = unsafe { crate::memory::PHYS_OFFSET };
    let root_virt = (phys_offset + root_phys) as *mut RootEntry;
    unsafe {
        core::ptr::write_bytes(root_virt as *mut u8, 0, 4096);
    }

    // 2. Allocate 4KB Context Table for target bus (256 ContextEntry)
    let Some(context_frame) = crate::memory::user_alloc_frame() else {
        crate::memory::user_free_frame(root_frame);
        return None;
    };
    let context_phys = context_frame.start_address().as_u64();
    let context_virt = (phys_offset + context_phys) as *mut ContextEntry;
    unsafe {
        core::ptr::write_bytes(context_virt as *mut u8, 0, 4096);
    }

    // Connect target_bdf.0 in Root Table
    unsafe {
        let root_entries = core::slice::from_raw_parts_mut(root_virt, 256);
        root_entries[bus as usize].set_context_table(context_phys);
    }

    // 3. Build 4-level Second-Level Page Table (PML4 -> PDPT -> PD -> PT) for Domain 1
    let Some(pml4_phys) = build_second_level_paging_for_dma() else {
        crate::memory::user_free_frame(context_frame);
        crate::memory::user_free_frame(root_frame);
        return None;
    };

    // 4. Configure Context Entry for target_bdf
    let context_index = ((dev_slot as usize) << 3) | (func as usize);
    let domain_id = 1u16;
    let aw_code = 2u8; // 010b = 48-bit 4-level paging

    unsafe {
        let context_entries = core::slice::from_raw_parts_mut(context_virt, 256);
        context_entries[context_index].set_second_level_paging(pml4_phys, domain_id, aw_code);

        crate::serial_println!(
            "[IOMMU] Configured Root[{}] -> Context[{}] for BDF ({}, {}, {}): DID={}, AW=48-bit, SLPTPTR=0x{:08X}, Present=true",
            bus, context_index, bus, dev_slot, func, domain_id, pml4_phys
        );
    }

    Some(root_phys)
}

fn free_iommu_tables(root_table_phys: u64, target_bus: u8) {
    let phys_offset = unsafe { crate::memory::PHYS_OFFSET };
    unsafe {
        let root_entries =
            core::slice::from_raw_parts((phys_offset + root_table_phys) as *const RootEntry, 256);
        let target_entry = &root_entries[target_bus as usize];
        if target_entry.is_present() {
            let context_phys = target_entry.lower & !0xFFF;
            if context_phys != 0 {
                crate::memory::user_free_frame(PhysFrame::containing_address(PhysAddr::new(
                    context_phys,
                )));
            }
        }
        crate::memory::user_free_frame(PhysFrame::containing_address(PhysAddr::new(
            root_table_phys,
        )));
    }
    teardown_domain1_slpt();
    *IOMMU_STATE.lock() = IommuState::empty();
}

// -----------------------------------------------------------------------------
// Dynamic IOMMU Second-Level Paging Engine
// -----------------------------------------------------------------------------

fn validate_dma_range(phys_addr: u64, pages: u64) -> Result<u64, &'static str> {
    if (phys_addr & 0xFFF) != 0 {
        return Err("IOMMU: phys_addr is not 4KB aligned");
    }
    if pages == 0 {
        return Err("IOMMU: pages must be greater than 0");
    }
    let byte_len = pages.checked_mul(4096).ok_or("IOMMU: DMA page count overflow")?;
    let end_addr = phys_addr
        .checked_add(byte_len)
        .ok_or("IOMMU: DMA physical range overflow")?;
    if end_addr > IOMMU_MAX_48BIT_ADDR {
        return Err("IOMMU: DMA range exceeds 48-bit address width");
    }
    Ok(end_addr)
}

fn push_mapped_run(runs: &mut Vec<(u64, u64)>, page_phys: u64) -> Result<(), &'static str> {
    if let Some((start, count)) = runs.last_mut() {
        if *start + *count * 4096 == page_phys {
            *count += 1;
            return Ok(());
        }
    }
    runs.try_reserve(1)
        .map_err(|_| "IOMMU: heap out of memory tracking rollback")?;
    runs.push((page_phys, 1));
    Ok(())
}

unsafe fn table_all_zero(entries: &[u64]) -> bool {
    entries.iter().all(|&e| e == 0)
}

unsafe fn unmap_range_and_prune_collect(
    pml4_phys: u64,
    phys_addr: u64,
    pages: u64,
    pruned: &mut Vec<PhysFrame>,
) {
    let phys_offset = crate::memory::PHYS_OFFSET;
    let pml4_entries = core::slice::from_raw_parts_mut((phys_offset + pml4_phys) as *mut u64, 512);
    let mut addr = phys_addr;
    let end_addr = phys_addr + pages * 4096;

    while addr < end_addr {
        let pml4_idx = ((addr >> 39) & 0x1FF) as usize;
        if (pml4_entries[pml4_idx] & IOMMU_SLPT_PRESENT_MASK) == 0 {
            let next = ((addr >> 39) + 1) << 39;
            addr = next.min(end_addr);
            continue;
        }
        let pdpt_phys = pml4_entries[pml4_idx] & !0xFFF;
        let pdpt_entries = core::slice::from_raw_parts_mut((phys_offset + pdpt_phys) as *mut u64, 512);

        let pdpt_idx = ((addr >> 30) & 0x1FF) as usize;
        if (pdpt_entries[pdpt_idx] & IOMMU_SLPT_PRESENT_MASK) == 0 {
            let next = ((addr >> 30) + 1) << 30;
            addr = next.min(end_addr);
            continue;
        }
        let pd_phys = pdpt_entries[pdpt_idx] & !0xFFF;
        let pd_entries = core::slice::from_raw_parts_mut((phys_offset + pd_phys) as *mut u64, 512);

        let pd_idx = ((addr >> 21) & 0x1FF) as usize;
        if (pd_entries[pd_idx] & IOMMU_SLPT_PRESENT_MASK) == 0 {
            let next = ((addr >> 21) + 1) << 21;
            addr = next.min(end_addr);
            continue;
        }
        let pt_phys = pd_entries[pd_idx] & !0xFFF;
        let pt_entries = core::slice::from_raw_parts_mut((phys_offset + pt_phys) as *mut u64, 512);

        let next_2mb = (((addr >> 21) + 1) << 21).min(end_addr);
        while addr < next_2mb {
            let pt_idx = ((addr >> 12) & 0x1FF) as usize;
            pt_entries[pt_idx] = 0;
            addr += 4096;
        }

        // Unlink empty PT -> PD -> PDPT hierarchy; caller frees after IOTLB invalidation.
        if table_all_zero(pt_entries) {
            pd_entries[pd_idx] = 0;
            pruned.push(PhysFrame::containing_address(PhysAddr::new(pt_phys)));

            if table_all_zero(pd_entries) {
                pdpt_entries[pdpt_idx] = 0;
                pruned.push(PhysFrame::containing_address(PhysAddr::new(pd_phys)));

                if table_all_zero(pdpt_entries) {
                    pml4_entries[pml4_idx] = 0;
                    pruned.push(PhysFrame::containing_address(PhysAddr::new(pdpt_phys)));
                }
            }
        }
    }
}

unsafe fn unmap_range_and_prune(pml4_phys: u64, phys_addr: u64, pages: u64) {
    let mut pruned = Vec::new();
    unmap_range_and_prune_collect(pml4_phys, phys_addr, pages, &mut pruned);
    for frame in pruned {
        crate::memory::user_free_frame(frame);
    }
}

unsafe fn rollback_mapped_runs(pml4_phys: u64, runs: &[(u64, u64)]) {
    for &(start, count) in runs {
        unmap_range_and_prune(pml4_phys, start, count);
    }
}

fn free_slpt_hierarchy(pml4_phys: u64) {
    let phys_offset = unsafe { crate::memory::PHYS_OFFSET };
    unsafe {
        let pml4 = core::slice::from_raw_parts((phys_offset + pml4_phys) as *const u64, 512);
        for &pml4e in pml4.iter() {
            if (pml4e & IOMMU_SLPT_PRESENT_MASK) == 0 {
                continue;
            }
            let pdpt_phys = pml4e & !0xFFF;
            let pdpt = core::slice::from_raw_parts((phys_offset + pdpt_phys) as *const u64, 512);
            for &pdpte in pdpt.iter() {
                if (pdpte & IOMMU_SLPT_PRESENT_MASK) == 0 {
                    continue;
                }
                let pd_phys = pdpte & !0xFFF;
                let pd = core::slice::from_raw_parts((phys_offset + pd_phys) as *const u64, 512);
                for &pde in pd.iter() {
                    if (pde & IOMMU_SLPT_PRESENT_MASK) == 0 {
                        continue;
                    }
                    let pt_phys = pde & !0xFFF;
                    crate::memory::user_free_frame(PhysFrame::containing_address(PhysAddr::new(pt_phys)));
                }
                crate::memory::user_free_frame(PhysFrame::containing_address(PhysAddr::new(pd_phys)));
            }
            crate::memory::user_free_frame(PhysFrame::containing_address(PhysAddr::new(pdpt_phys)));
        }
        crate::memory::user_free_frame(PhysFrame::containing_address(PhysAddr::new(pml4_phys)));
    }
}

fn teardown_domain1_slpt() {
    let pml4_to_free = IOMMU_STATE.lock().domain1_pml4.take();
    if let Some(pml4_phys) = pml4_to_free {
        free_slpt_hierarchy(pml4_phys);
    }
}

unsafe fn get_or_alloc_slpt_table(
    parent_entries: &[u64],
    index: usize,
    phys_offset: u64,
    err_msg: &'static str,
) -> Result<(u64, Option<PhysFrame>), &'static str> {
    if (parent_entries[index] & IOMMU_SLPT_PRESENT_MASK) != 0 {
        return Ok((parent_entries[index] & !0xFFF, None));
    }
    let frame = crate::memory::user_alloc_frame().ok_or(err_msg)?;
    let addr = frame.start_address().as_u64();
    core::ptr::write_bytes((phys_offset + addr) as *mut u8, 0, 4096);
    Ok((addr, Some(frame)))
}

unsafe fn map_single_slpt_page(
    pml4_phys: u64,
    phys_offset: u64,
    page_phys: u64,
    newly_mapped_runs: &mut Vec<(u64, u64)>,
) -> Result<(), &'static str> {
    let pml4_idx = ((page_phys >> 39) & 0x1FF) as usize;
    let pdpt_idx = ((page_phys >> 30) & 0x1FF) as usize;
    let pd_idx   = ((page_phys >> 21) & 0x1FF) as usize;
    let pt_idx   = ((page_phys >> 12) & 0x1FF) as usize;

    let pml4_entries = core::slice::from_raw_parts_mut((phys_offset + pml4_phys) as *mut u64, 512);
    let (pdpt_phys, new_pdpt) =
        get_or_alloc_slpt_table(pml4_entries, pml4_idx, phys_offset, "IOMMU: out of frames for PDPT")?;

    let pdpt_entries = core::slice::from_raw_parts_mut((phys_offset + pdpt_phys) as *mut u64, 512);
    let (pd_phys, new_pd) = match get_or_alloc_slpt_table(
        pdpt_entries,
        pdpt_idx,
        phys_offset,
        "IOMMU: out of frames for PD",
    ) {
        Ok(res) => res,
        Err(e) => {
            if let Some(f) = new_pdpt {
                crate::memory::user_free_frame(f);
            }
            return Err(e);
        }
    };

    let pd_entries = core::slice::from_raw_parts_mut((phys_offset + pd_phys) as *mut u64, 512);
    let (pt_phys, new_pt) = match get_or_alloc_slpt_table(
        pd_entries,
        pd_idx,
        phys_offset,
        "IOMMU: out of frames for PT",
    ) {
        Ok(res) => res,
        Err(e) => {
            if let Some(f) = new_pd {
                crate::memory::user_free_frame(f);
            }
            if let Some(f) = new_pdpt {
                crate::memory::user_free_frame(f);
            }
            return Err(e);
        }
    };

    let pt_entries = core::slice::from_raw_parts_mut((phys_offset + pt_phys) as *mut u64, 512);
    if (pt_entries[pt_idx] & IOMMU_SLPT_PRESENT_MASK) == 0 {
        if let Err(e) = push_mapped_run(newly_mapped_runs, page_phys) {
            if let Some(f) = new_pt {
                crate::memory::user_free_frame(f);
            }
            if let Some(f) = new_pd {
                crate::memory::user_free_frame(f);
            }
            if let Some(f) = new_pdpt {
                crate::memory::user_free_frame(f);
            }
            return Err(e);
        }
    }

    if new_pdpt.is_some() {
        pml4_entries[pml4_idx] = pdpt_phys | IOMMU_SLPT_PRESENT_MASK;
    }
    if new_pd.is_some() {
        pdpt_entries[pdpt_idx] = pd_phys | IOMMU_SLPT_PRESENT_MASK;
    }
    if new_pt.is_some() {
        pd_entries[pd_idx] = pt_phys | IOMMU_SLPT_PRESENT_MASK;
    }
    pt_entries[pt_idx] = page_phys | IOMMU_SLPT_PRESENT_MASK;
    Ok(())
}

/// Dynamically maps a physical DMA range `[phys_addr .. phys_addr + pages * 4096]`
/// into Domain 1 (RTL8139) 2nd-Level page table.
///
/// Validates alignment/bounds and rolls back all partial mappings and newly allocated
/// page-table frames on OOM without panicking.
pub fn map_iommu_dma_range(phys_addr: u64, pages: u64) -> Result<(), &'static str> {
    let end_addr = validate_dma_range(phys_addr, pages)?;

    let mapped = {
        let state = IOMMU_STATE.lock();
        let Some(pml4_phys) = state.domain1_pml4 else {
            return Ok(());
        };

        let phys_offset = unsafe { crate::memory::PHYS_OFFSET };
        let mut newly_mapped_runs: Vec<(u64, u64)> = Vec::new();

        for i in 0..pages {
            let page_phys = phys_addr + i * 4096;
            unsafe {
                if let Err(err) =
                    map_single_slpt_page(pml4_phys, phys_offset, page_phys, &mut newly_mapped_runs)
                {
                    rollback_mapped_runs(pml4_phys, &newly_mapped_runs);
                    if state.te_active && !newly_mapped_runs.is_empty() {
                        let _ = invalidate_iotlb_global(state.base_phys, state.iro_offset);
                    }
                    return Err(err);
                }
            }
        }

        if state.te_active && state.caching_mode {
            unsafe {
                invalidate_iotlb_global(state.base_phys, state.iro_offset)?;
            }
        }
        true
    };

    if mapped {
        crate::serial_println!(
            "[IOMMU] Dynamically mapped DMA Range: 0x{:08X}..0x{:08X} ({} pages) into Domain 1 2nd-Level Page Table",
            phys_addr, end_addr, pages
        );
    }
    Ok(())
}

/// Unmaps a physical DMA range `[phys_addr .. phys_addr + pages * 4096]` from
/// Domain 1's 2nd-Level page table, pruning empty intermediate tables and running
/// VT-d IOTLB global invalidation when translation is active.
pub fn unmap_iommu_dma_range(phys_addr: u64, pages: u64) -> Result<(), &'static str> {
    let end_addr = validate_dma_range(phys_addr, pages)?;

    let unmapped = {
        let state = IOMMU_STATE.lock();
        let Some(pml4_phys) = state.domain1_pml4 else {
            return Ok(());
        };

        unsafe {
            let mut pruned = Vec::new();
            unmap_range_and_prune_collect(pml4_phys, phys_addr, pages, &mut pruned);
            let inv_res = if state.te_active {
                invalidate_iotlb_global(state.base_phys, state.iro_offset)
            } else {
                Ok(())
            };
            for frame in pruned {
                crate::memory::user_free_frame(frame);
            }
            inv_res?;
        }
        true
    };

    if unmapped {
        crate::serial_println!(
            "[IOMMU] Unmapped DMA Range: 0x{:08X}..0x{:08X} ({} pages) from Domain 1 2nd-Level Page Table",
            phys_addr, end_addr, pages
        );
    }
    Ok(())
}

/// Read-only Domain 1 SLPT lookup for `phys_addr`.
/// Returns `Some(pte)` when the 4KB page containing `phys_addr` is mapped with
/// Read/Write permissions, or `None` when absent or Domain 1 SLPT is uninitialized.
pub fn lookup_iommu_dma_mapping(phys_addr: u64) -> Option<u64> {
    if phys_addr >= IOMMU_MAX_48BIT_ADDR {
        return None;
    }
    let state = IOMMU_STATE.lock();
    let pml4_phys = state.domain1_pml4?;
    let phys_offset = unsafe { crate::memory::PHYS_OFFSET };

    let pml4_idx = ((phys_addr >> 39) & 0x1FF) as usize;
    let pdpt_idx = ((phys_addr >> 30) & 0x1FF) as usize;
    let pd_idx   = ((phys_addr >> 21) & 0x1FF) as usize;
    let pt_idx   = ((phys_addr >> 12) & 0x1FF) as usize;

    unsafe {
        let pml4 = core::slice::from_raw_parts((phys_offset + pml4_phys) as *const u64, 512);
        let pml4e = pml4[pml4_idx];
        if (pml4e & IOMMU_SLPT_PRESENT_MASK) == 0 {
            return None;
        }

        let pdpt = core::slice::from_raw_parts((phys_offset + (pml4e & !0xFFF)) as *const u64, 512);
        let pdpte = pdpt[pdpt_idx];
        if (pdpte & IOMMU_SLPT_PRESENT_MASK) == 0 {
            return None;
        }

        let pd = core::slice::from_raw_parts((phys_offset + (pdpte & !0xFFF)) as *const u64, 512);
        let pde = pd[pd_idx];
        if (pde & IOMMU_SLPT_PRESENT_MASK) == 0 {
            return None;
        }

        let pt = core::slice::from_raw_parts((phys_offset + (pde & !0xFFF)) as *const u64, 512);
        let pte = pt[pt_idx];
        if (pte & IOMMU_SLPT_PRESENT_MASK) == 0 {
            return None;
        }
        Some(pte)
    }
}

/// Builds a 4-level page table for Domain 1 and maps all pre-registered DMA regions.
fn build_second_level_paging_for_dma() -> Option<u64> {
    let phys_offset = unsafe { crate::memory::PHYS_OFFSET };

    let pml4_frame = crate::memory::user_alloc_frame()?;
    let pml4_phys = pml4_frame.start_address().as_u64();
    let pml4_virt = (phys_offset + pml4_phys) as *mut u64;

    unsafe {
        core::ptr::write_bytes(pml4_virt as *mut u8, 0, 4096);
    }

    {
        IOMMU_STATE.lock().domain1_pml4 = Some(pml4_phys);
    }

    crate::serial_println!(
        "[IOMMU] 2nd-Level Page Table (Domain 1) initialized: PML4=0x{:08X} (Dynamic allocation ready)",
        pml4_phys
    );

    // Copy pre-registered DMA regions out of DMA_REGIONS and drop its lock
    // before calling map_iommu_dma_range so locks never nest.
    let pre_registered: Vec<(u64, u64)> = {
        let reg = crate::dma_region::DMA_REGIONS.lock();
        reg.values().copied().collect()
    };

    for (phys, pages) in pre_registered {
        crate::serial_println!(
            "[IOMMU] Mapping pre-registered DMA region 0x{:08X} ({} pages)...",
            phys, pages
        );
        if let Err(err) = map_iommu_dma_range(phys, pages) {
            crate::serial_println!(
                "[IOMMU] ERROR: Failed to map pre-registered DMA region 0x{:08X} ({} pages): {}",
                phys, pages, err
            );
            teardown_domain1_slpt();
            return None;
        }
    }

    Some(pml4_phys)
}

/// Installs a temporary Domain 1 SLPT PML4 for regression tests on platforms
/// without ACPI DMAR hardware, returning the saved prior `IommuState`.
#[cfg(feature = "kernel-regression")]
pub fn enter_temporary_slpt_for_test() -> Option<IommuState> {
    let pml4_frame = crate::memory::user_alloc_frame()?;
    let pml4_phys = pml4_frame.start_address().as_u64();
    let phys_offset = unsafe { crate::memory::PHYS_OFFSET };
    unsafe {
        core::ptr::write_bytes((phys_offset + pml4_phys) as *mut u8, 0, 4096);
    }
    let mut state = IOMMU_STATE.lock();
    let prev = *state;
    *state = IommuState {
        base_phys: 0,
        iro_offset: 0,
        fro_offset: 0,
        caching_mode: false,
        te_active: false,
        domain1_pml4: Some(pml4_phys),
        target_bdf: (0, 2, 0),
        num_fault_records: 0,
    };
    Some(prev)
}

/// Tears down the temporary Domain 1 SLPT installed by `enter_temporary_slpt_for_test`
/// and restores `prev`.
#[cfg(feature = "kernel-regression")]
pub fn exit_temporary_slpt_for_test(prev: IommuState) {
    let pml4_to_free = {
        let mut state = IOMMU_STATE.lock();
        let pml4 = state.domain1_pml4.take();
        *state = prev;
        pml4
    };
    if let Some(pml4_phys) = pml4_to_free {
        free_slpt_hierarchy(pml4_phys);
    }
}
