#![no_std]
#![no_main]

use libspark::{
    fd, ipc, println, process, raw_syscall0, raw_syscall3, TransferMode, SYS_FORK, SYS_READ,
    SYS_WRITE,
};

const KERNEL_BAD_PTR: u64 = 0xFFFF_8000_0000_0000;

#[no_mangle]
pub extern "C" fn _start() -> ! {
    println!("[SLICE] START");

    // 1. IPC self-roundtrip: create_endpoint -> send -> try_recv -> byte-compare
    let ep_id = match ipc::create_endpoint(8) {
        Ok(id) => id,
        Err(e) => {
            println!("[SLICE] FAIL ipc create_endpoint: {:?}", e);
            process::exit(10);
        }
    };
    let msg = b"sparkos-ipc-slice-msg";
    if let Err(e) = ipc::send(ep_id, msg) {
        println!("[SLICE] FAIL ipc send: {:?}", e);
        process::exit(11);
    }
    let mut rx_buf = [0u8; 64];
    let rx_len = match ipc::try_recv(ep_id, &mut rx_buf) {
        Ok(n) => n,
        Err(e) => {
            println!("[SLICE] FAIL ipc try_recv: {:?}", e);
            process::exit(12);
        }
    };
    if rx_len != msg.len() || &rx_buf[..rx_len] != msg {
        println!("[SLICE] FAIL ipc payload mismatch len={}", rx_len);
        process::exit(13);
    }
    println!("[SLICE] PASS ipc roundtrip (ep={})", ep_id);

    // 1b. IPC TransferMode::Transfer capability registration & zero-leak check
    let cap_ep_a = match ipc::create_endpoint(4) {
        Ok(id) => id,
        Err(e) => {
            println!("[SLICE] FAIL create cap_ep_a: {:?}", e);
            process::exit(14);
        }
    };
    if let Err(e) = ipc::send_with_cap(ep_id, b"XFER1", cap_ep_a, TransferMode::Transfer) {
        println!("[SLICE] FAIL send_with_cap XFER1: {:?}", e);
        process::exit(15);
    }
    let mut xfer_buf = [0u8; 16];
    let (xfer_len, [recv_fd, recv_gen], cap_status) = match ipc::try_recv_with_cap(ep_id, &mut xfer_buf) {
        Ok(v) => v,
        Err(e) => {
            println!("[SLICE] FAIL try_recv_with_cap XFER1: {:?}", e);
            process::exit(16);
        }
    };
    if xfer_len != 5 || &xfer_buf[..5] != b"XFER1" || cap_status != 0 || recv_fd < 1000 || recv_gen == 0 {
        println!(
            "[SLICE] FAIL XFER1 invalid cap recv len={} status={} fd={} gen={}",
            xfer_len, cap_status, recv_fd, recv_gen
        );
        process::exit(17);
    }
    // Re-transfer the received FD to prove it was registered in receiver's cap_table
    if let Err(e) = ipc::send_with_cap(ep_id, b"XFER2", recv_fd, TransferMode::Transfer) {
        println!("[SLICE] FAIL re-transfer recv_fd {}: {:?}", recv_fd, e);
        process::exit(18);
    }
    // Drop the second transferred cap via out_cap_ptr == 0 (must not leak CapSlot)
    let drop_len = match ipc::try_recv(ep_id, &mut xfer_buf) {
        Ok(n) => n,
        Err(e) => {
            println!("[SLICE] FAIL try_recv(out_cap_ptr=0) XFER2: {:?}", e);
            process::exit(19);
        }
    };
    if drop_len != 5 || &xfer_buf[..5] != b"XFER2" {
        println!("[SLICE] FAIL XFER2 payload mismatch");
        process::exit(19);
    }
    // Also transfer a live cap, receive into cap_table, and leave it open on exit
    // so destroy_process_cspace reclamation is verified by kernel active_slot_count().
    let cap_ep_b = match ipc::create_endpoint(4) {
        Ok(id) => id,
        Err(e) => {
            println!("[SLICE] FAIL create cap_ep_b: {:?}", e);
            process::exit(14);
        }
    };
    if let Err(e) = ipc::send_with_cap(ep_id, b"XFER3", cap_ep_b, TransferMode::Transfer) {
        println!("[SLICE] FAIL send_with_cap XFER3: {:?}", e);
        process::exit(15);
    }
    let (l3, [recv_fd_b, gen_b], s3) = match ipc::try_recv_with_cap(ep_id, &mut xfer_buf) {
        Ok(v) => v,
        Err(e) => {
            println!("[SLICE] FAIL try_recv_with_cap XFER3: {:?}", e);
            process::exit(16);
        }
    };
    if l3 != 5 || &xfer_buf[..5] != b"XFER3" || s3 != 0 || recv_fd_b < 1000 || gen_b == 0 {
        println!("[SLICE] FAIL XFER3 invalid cap recv");
        process::exit(17);
    }
    println!("[SLICE] PASS ipc cap transfer & out_cap_ptr=0 drop (fd={}, fd_b={})", recv_fd, recv_fd_b);

    // 2. SPFS file lifecycle: open(/etc/hostname, O_RDONLY) -> read -> compare "sparkos\n" -> close
    let host_fd = match fd::open("/etc/hostname", fd::O_RDONLY) {
        Ok(f) => f,
        Err(e) => {
            println!("[SLICE] FAIL open /etc/hostname: {:?}", e);
            process::exit(20);
        }
    };
    let mut file_buf = [0u8; 32];
    let nread = match fd::read(host_fd, &mut file_buf) {
        Ok(n) => n,
        Err(e) => {
            println!("[SLICE] FAIL read /etc/hostname: {:?}", e);
            process::exit(21);
        }
    };
    let expected = b"sparkos\n";
    if nread != expected.len() || &file_buf[..nread] != expected {
        println!("[SLICE] FAIL /etc/hostname content mismatch nread={}", nread);
        process::exit(22);
    }
    // Depends on kernel-harden granting Rights::DESTROY on SYS_OPEN
    if let Err(e) = fd::close(host_fd) {
        println!("[SLICE] FAIL close /etc/hostname: {:?}", e);
        process::exit(23);
    }
    println!("[SLICE] PASS fs /etc/hostname open/read/close");

    // 3. Deprecated SYS_FORK must return -38 (ENOSYS)
    let fork_ret = unsafe { raw_syscall0(SYS_FORK) as i64 };
    if fork_ret != -38 {
        println!("[SLICE] FAIL SYS_FORK returned {} (expected -38)", fork_ret);
        process::exit(30);
    }
    println!("[SLICE] PASS SYS_FORK == -38");

    // 4. Kernel-space pointer EFAULT (-14) enforcement on SYS_READ and SYS_WRITE
    let read_efault = unsafe { raw_syscall3(SYS_READ, 0, KERNEL_BAD_PTR, 16) as i64 };
    if read_efault != -14 {
        println!("[SLICE] FAIL SYS_READ(kernel ptr) returned {} (expected -14)", read_efault);
        process::exit(40);
    }
    let write_efault = unsafe { raw_syscall3(SYS_WRITE, 1, KERNEL_BAD_PTR, 16) as i64 };
    if write_efault != -14 {
        println!("[SLICE] FAIL SYS_WRITE(kernel ptr) returned {} (expected -14)", write_efault);
        process::exit(41);
    }
    println!("[SLICE] PASS EFAULT == -14 on SYS_READ/SYS_WRITE");

    println!("[SLICE] ALL PASS");
    process::exit(0);
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    process::exit(99);
}
