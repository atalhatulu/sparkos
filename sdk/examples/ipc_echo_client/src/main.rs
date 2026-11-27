#![no_std]
#![no_main]

use libspark::{fd, ipc, println, process, ErrorCode};

const ECHO_EPS_PATH: &str = "/etc/echo_eps";

fn read_endpoints() -> Result<(u32, u32), u64> {
    let ep_fd = fd::open(ECHO_EPS_PATH, fd::O_RDONLY).map_err(|_| 10u64)?;
    let mut raw = [0u8; 8];
    let mut offset = 0usize;
    while offset < raw.len() {
        match fd::read(ep_fd, &mut raw[offset..]) {
            Ok(0) => {
                let _ = fd::close(ep_fd);
                return Err(11);
            }
            Ok(n) => offset += n,
            Err(_) => {
                let _ = fd::close(ep_fd);
                return Err(12);
            }
        }
    }
    fd::close(ep_fd).map_err(|_| 13u64)?;

    let req_ep = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
    let rep_ep = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
    Ok((req_ep, rep_ep))
}

#[no_mangle]
pub extern "C" fn _start() -> ! {
    let (req_ep, rep_ep) = match read_endpoints() {
        Ok(eps) => eps,
        Err(code) => {
            println!("[IPC_CLIENT] FAIL read_endpoints code={}", code);
            process::exit(code);
        }
    };

    // CAP_INV-1: client holds WRITE on req_ep (not READ) and READ on rep_ep (not WRITE).
    let mut tmp = [0u8; 16];
    if ipc::try_recv(req_ep, &mut tmp) != Err(ErrorCode::PermissionDenied) {
        println!("[IPC_CLIENT] FAIL try_recv(req_ep) not denied");
        process::exit(20);
    }
    if ipc::send(rep_ep, b"DENY") != Err(ErrorCode::PermissionDenied) {
        println!("[IPC_CLIENT] FAIL send(rep_ep) not denied");
        process::exit(21);
    }

    const CASES: &[(&[u8], &[u8])] = &[
        (b"PING", b"ECHO:PING"),
        (b"SPARKV2", b"ECHO:SPARKV2"),
        (b"TEST3", b"ECHO:TEST3"),
    ];

    let mut rx = [0u8; 72];
    for (idx, &(req, expected)) in CASES.iter().enumerate() {
        if let Err(e) = ipc::send(req_ep, req) {
            println!("[IPC_CLIENT] FAIL send case {}: {:?}", idx, e);
            process::exit(30 + idx as u64);
        }
        let n = match ipc::recv(rep_ep, &mut rx) {
            Ok(n) => n,
            Err(e) => {
                println!("[IPC_CLIENT] FAIL recv case {}: {:?}", idx, e);
                process::exit(40 + idx as u64);
            }
        };
        if n != expected.len() || &rx[..n] != expected {
            println!("[IPC_CLIENT] FAIL payload mismatch case {} len={}", idx, n);
            process::exit(50 + idx as u64);
        }
    }

    if let Err(e) = ipc::send(req_ep, b"QUIT") {
        println!("[IPC_CLIENT] FAIL send QUIT: {:?}", e);
        process::exit(60);
    }
    let bye_len = match ipc::recv(rep_ep, &mut rx) {
        Ok(n) => n,
        Err(e) => {
            println!("[IPC_CLIENT] FAIL recv BYE: {:?}", e);
            process::exit(61);
        }
    };
    if bye_len != 3 || &rx[..bye_len] != b"BYE" {
        println!("[IPC_CLIENT] FAIL expected BYE len={}", bye_len);
        process::exit(62);
    }

    println!("[IPC_CLIENT] PASS CAP_INV-1 + 3x echo + QUIT/BYE");
    process::exit(0);
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    process::exit(99);
}
