//! Optional in-worker RSS reads at the same points in each PIOP benchmark.

use std::sync::OnceLock;

pub fn process_status_kib(label: &str) -> Option<u64> {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    if !*ENABLED.get_or_init(|| std::env::var_os("MIKROS_COMPONENT_RSS").is_some()) {
        return None;
    }
    read_status_kib(label)
}

#[cfg(not(target_os = "macos"))]
fn read_status_kib(label: &str) -> Option<u64> {
    std::fs::read_to_string("/proc/self/status")
        .expect("read Linux process status")
        .lines()
        .find_map(|line| {
            line.strip_prefix(label)?
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        })
}

#[cfg(target_os = "macos")]
fn read_status_kib(label: &str) -> Option<u64> {
    use std::mem::{MaybeUninit, size_of};

    match label {
        "VmHWM:" => {
            let mut usage = MaybeUninit::<libc::rusage>::uninit();
            // SAFETY: The platform fills a rusage for this process on success.
            let result = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
            assert_eq!(result, 0, "getrusage failed");
            Some((unsafe { usage.assume_init() }.ru_maxrss as u64).div_ceil(1024))
        }
        "VmRSS:" => {
            let mut info = MaybeUninit::<libc::proc_taskinfo>::uninit();
            let size = size_of::<libc::proc_taskinfo>() as libc::c_int;
            // SAFETY: The writable buffer matches PROC_PIDTASKINFO for this process.
            let result = unsafe {
                libc::proc_pidinfo(
                    libc::getpid(),
                    libc::PROC_PIDTASKINFO,
                    0,
                    info.as_mut_ptr().cast(),
                    size,
                )
            };
            assert_eq!(result, size, "proc_pidinfo failed");
            Some(
                unsafe { info.assume_init() }
                    .pti_resident_size
                    .div_ceil(1024),
            )
        }
        _ => panic!("unsupported RSS label: {label}"),
    }
}
