#![no_std]
#![no_main]

use libspark::println;

#[no_mangle]
pub extern "C" fn _start() -> ! {
    let entries = ["/bin", "/etc", "/etc/hostname", "/bin/hello"];
    let mut all_ok = true;
    for path in entries {
        match libspark::fd::stat(path) {
            Ok(st) => {
                if st.is_dir() {
                    println!("[dir]  {}", path);
                } else {
                    println!("[file] {} ({} bytes)", path, st.st_size);
                }
            }
            Err(_) => {
                println!("ls: cannot stat {}", path);
                all_ok = false;
            }
        }
    }
    libspark::process::exit(if all_ok { 0 } else { 1 });
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    libspark::process::exit(1);
}
