#![no_std]
#![no_main]

use libspark::{fd, ipc, println, process, ErrorCode};

const ECHO_EPS_PATH: &str = "/etc/echo_eps";
const PREFIX: &[u8] = b"ECHO:";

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
            println!("[IPC_SERVER] FAIL read_endpoints code={}", code);
            process::exit(code);
        }
    };

    // Enforce capability attenuation on server side: READ-only on req_ep, WRITE-only on rep_ep.
    if ipc::send(req_ep, b"DENY") != Err(ErrorCode::PermissionDenied) {
        println!("[IPC_SERVER] FAIL send(req_ep) not denied");
        process::exit(14);
    }
    let mut probe = [0u8; 8];
    if ipc::try_recv(rep_ep, &mut probe) != Err(ErrorCode::PermissionDenied) {
        println!("[IPC_SERVER] FAIL try_recv(rep_ep) not denied");
        process::exit(15);
    }

    let mut rx = [0u8; 64];
    let mut tx = [0u8; 72];
    tx[..PREFIX.len()].copy_from_slice(PREFIX);

    loop {
        let n = match ipc::recv(req_ep, &mut rx) {
            Ok(n) => n,
            Err(e) => {
                println!("[IPC_SERVER] FAIL recv(req_ep): {:?}", e);
                process::exit(20);
            }
        };

        let payload = &rx[..n];
        if payload == b"QUIT" {
            if let Err(e) = ipc::send(rep_ep, b"BYE") {
                println!("[IPC_SERVER] FAIL send(BYE): {:?}", e);
                process::exit(21);
            }
            println!("[IPC_SERVER] QUIT -> BYE");
            process::exit(0);
        }

        if n > 64 {
            process::exit(22);
        }
        tx[PREFIX.len()..PREFIX.len() + n].copy_from_slice(payload);
        if let Err(e) = ipc::send(rep_ep, &tx[..PREFIX.len() + n]) {
            println!("[IPC_SERVER] FAIL send(ECHO): {:?}", e);
            process::exit(23);
        }
    }
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    process::exit(99);
}
