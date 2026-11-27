#![no_std]
#![no_main]

use libspark::println;

fn cat_file(path: &str) -> bool {
    match libspark::fd::open(path, libspark::fd::O_RDONLY) {
        Ok(fd) => {
            let mut buf = [0u8; 128];
            if let Ok(len) = libspark::fd::read(fd, &mut buf) {
                if let Ok(s) = core::str::from_utf8(&buf[..len]) {
                    println!("{}", s.trim_end_matches('\n'));
                }
            }
            let _ = libspark::fd::close(fd);
            true
        }
        Err(_) => {
            println!("cat: failed to open {}", path);
            false
        }
    }
}

#[no_mangle]
pub extern "C" fn _start() -> ! {
    let ok_host = cat_file("/etc/hostname");
    let ok_ver = cat_file("/etc/version");
    libspark::process::exit(if ok_host && ok_ver { 0 } else { 1 });
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    libspark::process::exit(1);
}
