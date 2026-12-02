//! Stand-in for an emulator that keeps the guest PE file mapped.

use std::ffi::c_void;
use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::{Duration, Instant};

unsafe extern "C" {
    fn mmap(
        addr: *mut c_void,
        len: usize,
        prot: i32,
        flags: i32,
        fd: i32,
        offset: i64,
    ) -> *mut c_void;
}

fn wait_for(marker: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !Path::new(marker).exists() {
        assert!(Instant::now() < deadline, "waiting for {marker}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn main() {
    let file_name = std::env::args_os().nth(1).expect("PE path");
    fs::write("/proc/self/comm", "game.exe").unwrap();
    fs::write("host-ready", std::process::id().to_string()).unwrap();
    wait_for("map-game");

    let file = File::open(file_name).unwrap();
    // SAFETY: a read-only, private file mapping remains valid until process exit.
    let mapping = unsafe { mmap(std::ptr::null_mut(), 4096, 1, 2, file.as_raw_fd(), 0) };
    assert_ne!(mapping as isize, -1, "{}", std::io::Error::last_os_error());
    wait_for("finish-game");
}
