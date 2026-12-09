//! Safe wrappers over the macOS process and IOKit APIs the sampler needs.
//!
//! What an unprivileged app may read (verified on macOS 26):
//!
//! | API                                   | own processes | other users' processes |
//! |---------------------------------------|---------------|------------------------|
//! | `sysctl(KERN_PROC)` → `kinfo_proc`    | yes           | yes                    |
//! | `proc_pidpath`                        | yes           | yes                    |
//! | `proc_pidinfo(PROC_PIDTASKINFO)`      | yes           | EPERM                  |
//! | `proc_pid_rusage`                     | yes           | EPERM                  |
//! | `proc_pidinfo(PROC_PIDTBSDINFO)`      | yes           | EPERM                  |
//! | IOKit `IOBlockStorageDriver` stats    | n/a (device-level, always readable)    |
//!
//! So identity (pid, parent, owner, start time, coarse state, exe) is available
//! for every process, while CPU time, memory and disk I/O are only available
//! for processes owned by the current user. (`ps`/`top` get the rest because
//! they are setuid root.)

use std::ffi::{c_char, c_void, CStr};
use std::io;
use std::sync::OnceLock;

// --- kinfo_proc ------------------------------------------------------------

/// `sizeof(struct kinfo_proc)` and field offsets on 64-bit macOS (arm64 and
/// x86_64 share the LP64 layout). libc doesn't bind `kinfo_proc`, so we read
/// the fields we need from the raw bytes; the values were taken from
/// `offsetof()` in C and are checked by the tests (a wrong size makes every
/// lookup fail).
const KINFO_PROC_SIZE: usize = 648;
const OFF_START_SEC: usize = 0; // kp_proc.p_starttime.tv_sec (i64)
const OFF_STAT: usize = 36; // kp_proc.p_stat (char)
const OFF_PID: usize = 40; // kp_proc.p_pid (i32)
const OFF_COMM: usize = 243; // kp_proc.p_comm (char[MAXCOMLEN + 1])
const COMM_LEN: usize = 17;
const OFF_UID: usize = 420; // kp_eproc.e_ucred.cr_uid (u32)
const OFF_PPID: usize = 560; // kp_eproc.e_ppid (i32)

/// `p_stat` values from `<sys/proc.h>`.
pub(crate) const SIDL: u8 = 1;
pub(crate) const SRUN: u8 = 2;
pub(crate) const SSTOP: u8 = 4;
pub(crate) const SZOMB: u8 = 5;

/// The parts of `kinfo_proc` we use. Readable for every process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KinfoProc {
    pub pid: u32,
    pub ppid: u32,
    /// Effective user id (what `ps` and Activity Monitor show as the user).
    pub uid: u32,
    /// Unix seconds.
    pub start_time: u64,
    /// Raw `p_stat`. On macOS this is only SIDL/SRUN/SSTOP/SZOMB: a sleeping
    /// process is still SRUN; real run state lives in the threads.
    pub stat: u8,
    /// Kernel command name, truncated to 16 bytes. Changes on exec.
    pub comm: String,
}

impl KinfoProc {
    fn parse(raw: &[u8]) -> Self {
        let i32_at = |off: usize| i32::from_ne_bytes(raw[off..off + 4].try_into().unwrap());
        let u32_at = |off: usize| u32::from_ne_bytes(raw[off..off + 4].try_into().unwrap());
        let i64_at = |off: usize| i64::from_ne_bytes(raw[off..off + 8].try_into().unwrap());
        let comm = &raw[OFF_COMM..OFF_COMM + COMM_LEN];
        let comm_len = comm.iter().position(|&b| b == 0).unwrap_or(COMM_LEN);
        Self {
            pid: i32_at(OFF_PID).max(0) as u32,
            ppid: i32_at(OFF_PPID).max(0) as u32,
            uid: u32_at(OFF_UID),
            start_time: i64_at(OFF_START_SEC).max(0) as u64,
            stat: raw[OFF_STAT],
            comm: String::from_utf8_lossy(&comm[..comm_len]).into_owned(),
        }
    }
}

/// Every process on the system, in one `sysctl` call.
pub(crate) fn all_processes() -> io::Result<Vec<KinfoProc>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_ALL];
    // The process table can grow between the size query and the read; retry.
    for _ in 0..4 {
        let mut len: libc::size_t = 0;
        // SAFETY: a null buffer asks the kernel for the needed size only.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                std::ptr::null_mut(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        len += 32 * KINFO_PROC_SIZE; // headroom for processes spawned meanwhile
        let mut buf = vec![0u8; len];
        // SAFETY: `buf` is valid for writes of `len` bytes; the kernel updates `len`.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENOMEM) {
                continue;
            }
            return Err(err);
        }
        if !len.is_multiple_of(KINFO_PROC_SIZE) {
            return Err(io::Error::other("unexpected kinfo_proc size"));
        }
        let (records, _) = buf[..len].as_chunks::<KINFO_PROC_SIZE>();
        return Ok(records.iter().map(|r| KinfoProc::parse(r)).collect());
    }
    Err(io::Error::other("process table kept growing"))
}

/// One process by pid, or `None` if it doesn't exist (any user's process).
pub(crate) fn process(pid: u32) -> Option<KinfoProc> {
    let mut mib = [
        libc::CTL_KERN,
        libc::KERN_PROC,
        libc::KERN_PROC_PID,
        i32::try_from(pid).ok()?,
    ];
    let mut buf = [0u8; KINFO_PROC_SIZE];
    let mut len: libc::size_t = KINFO_PROC_SIZE;
    // SAFETY: `buf` is valid for writes of `len` bytes; the kernel updates `len`.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            4,
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    // A missing pid is not an error: the kernel just returns zero bytes.
    (rc == 0 && len == KINFO_PROC_SIZE).then(|| KinfoProc::parse(&buf))
}

// --- per-process accounting (own processes only) ---------------------------

/// CPU, memory and thread state from `PROC_PIDTASKINFO`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TaskStats {
    /// User + system CPU time, nanoseconds, including exited threads.
    pub cpu_time_ns: u64,
    pub resident_bytes: u64,
    pub running_threads: i32,
}

/// `None` for other users' processes (EPERM), zombies and exited processes.
pub(crate) fn task_stats(pid: u32) -> Option<TaskStats> {
    let pid = i32::try_from(pid).ok()?;
    // SAFETY: proc_taskinfo is plain old data, so all-zero is a valid value.
    let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    // SAFETY: `info` is valid for writes of `size` bytes.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKINFO,
            0,
            std::ptr::addr_of_mut!(info).cast(),
            size,
        )
    };
    (written == size).then(|| TaskStats {
        cpu_time_ns: abs_to_ns(info.pti_total_user.saturating_add(info.pti_total_system)),
        resident_bytes: info.pti_resident_size,
        running_threads: info.pti_numrunning,
    })
}

/// Lifetime (bytes read, bytes written) from `proc_pid_rusage`; `None` for
/// other users' processes.
pub(crate) fn disk_io(pid: u32) -> Option<(u64, u64)> {
    let pid = i32::try_from(pid).ok()?;
    // SAFETY: rusage_info_v2 is plain old data, so all-zero is a valid value.
    let mut info: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
    // SAFETY: the kernel writes one rusage_info_v2 into `info` (the API takes
    // the buffer as `rusage_info_t *` for historical reasons).
    let rc = unsafe {
        libc::proc_pid_rusage(
            pid,
            libc::RUSAGE_INFO_V2,
            std::ptr::addr_of_mut!(info).cast(),
        )
    };
    (rc == 0).then_some((info.ri_diskio_bytesread, info.ri_diskio_byteswritten))
}

/// Executable path (any user's process; `None` for zombies and kernel_task).
pub(crate) fn exe_path(pid: u32) -> Option<String> {
    let pid = i32::try_from(pid).ok()?;
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: `buf` is valid for writes of `buf.len()` bytes.
    let len = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    let len = usize::try_from(len).ok().filter(|&l| l > 0)?;
    Some(String::from_utf8_lossy(&buf[..len]).into_owned())
}

/// `argv[0]` as the process was launched (what `ps -c` shows). Readable only for
/// the current user's processes; `None` otherwise or if the args can't be parsed.
pub(crate) fn argv0(pid: u32) -> Option<String> {
    let pid = i32::try_from(pid).ok()?;
    let mut argmax: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>();
    let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
    // SAFETY: `argmax` is valid for writes of `len` bytes.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&mut argmax as *mut libc::c_int).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || argmax <= 0 {
        return None;
    }
    thread_local! {
        // Reused across calls: ARGMAX is ~1 MB and this runs for every process.
        static BUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    BUF.with_borrow_mut(|buf| {
        if buf.len() < argmax as usize {
            buf.resize(argmax as usize, 0);
        }
        let mut len = buf.len();
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        // SAFETY: `buf` is valid for writes of `len` bytes.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return None;
        }
        parse_procargs2_argv0(&buf[..len.min(buf.len())])
    })
}

/// `KERN_PROCARGS2` layout: `int argc`, the exec path, NUL padding, then argv.
fn parse_procargs2_argv0(buf: &[u8]) -> Option<String> {
    let argc = i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?);
    if argc < 1 {
        return None;
    }
    let rest = &buf[4..];
    let exec_end = rest.iter().position(|&b| b == 0)?;
    let rest = &rest[exec_end..];
    let start = rest.iter().position(|&b| b != 0)?;
    let rest = &rest[start..];
    let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
    let arg = String::from_utf8_lossy(&rest[..end]).into_owned();
    (!arg.is_empty()).then_some(arg)
}

/// `mach_timebase_info_data_t`; declared here because libc deprecates its
/// Mach bindings in favour of the mach2 crate.
#[repr(C)]
struct MachTimebaseInfo {
    numer: u32,
    denom: u32,
}

extern "C" {
    fn mach_timebase_info(info: *mut MachTimebaseInfo) -> libc::kern_return_t;
}

/// Task CPU times are in the kernel's Mach absolute-time units (1 ns on Intel,
/// 125/3 ns on Apple Silicon).
fn abs_to_ns(abs: u64) -> u64 {
    static TIMEBASE: OnceLock<(u64, u64)> = OnceLock::new();
    let &(numer, denom) = TIMEBASE.get_or_init(|| {
        // Under Rosetta, mach_timebase_info reports Intel's 1/1, but the kernel
        // still returns task times in native Apple Silicon ticks (24 MHz).
        if is_translated() {
            return (125, 3);
        }
        let mut info = MachTimebaseInfo { numer: 0, denom: 0 };
        // SAFETY: writes one mach_timebase_info into `info`.
        let ok = unsafe { mach_timebase_info(&mut info) } == 0 && info.denom != 0;
        if ok {
            (u64::from(info.numer), u64::from(info.denom))
        } else {
            (1, 1)
        }
    });
    (u128::from(abs) * u128::from(numer) / u128::from(denom)) as u64
}

/// Whether this x86_64 process runs under Rosetta 2.
fn is_translated() -> bool {
    let mut value: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>();
    // SAFETY: `value` is valid for writes of `len` bytes. The sysctl doesn't
    // exist on Intel Macs (ENOENT), which means "not translated".
    let rc = unsafe {
        libc::sysctlbyname(
            c"sysctl.proc_translated".as_ptr(),
            std::ptr::addr_of_mut!(value).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    rc == 0 && value == 1
}

// --- physical disk I/O (IOKit) ---------------------------------------------

type CFTypeRef = *const c_void;
type IoObject = libc::mach_port_t;

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOServiceMatching(name: *const c_char) -> CFTypeRef;
    fn IOServiceGetMatchingServices(
        main_port: libc::mach_port_t,
        matching: CFTypeRef,
        existing: *mut IoObject,
    ) -> libc::kern_return_t;
    fn IOIteratorNext(iterator: IoObject) -> IoObject;
    fn IOObjectRelease(object: IoObject) -> libc::kern_return_t;
    fn IORegistryEntryGetRegistryEntryID(entry: IoObject, id: *mut u64) -> libc::kern_return_t;
    fn IORegistryEntryCreateCFProperty(
        entry: IoObject,
        key: CFTypeRef,
        allocator: CFTypeRef,
        options: u32,
    ) -> CFTypeRef;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFStringCreateWithCString(alloc: CFTypeRef, s: *const c_char, encoding: u32) -> CFTypeRef;
    fn CFDictionaryGetValue(dict: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
    fn CFNumberGetValue(number: CFTypeRef, kind: isize, out: *mut c_void) -> u8;
    fn CFGetTypeID(cf: CFTypeRef) -> usize;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFRelease(cf: CFTypeRef);
}

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CF_NUMBER_SINT64_TYPE: isize = 4;

/// An owned CoreFoundation object, released on drop.
struct Cf(CFTypeRef);

impl Cf {
    fn string(s: &CStr) -> Option<Self> {
        // SAFETY: `s` is a valid NUL-terminated string; null allocator = default.
        let r = unsafe {
            CFStringCreateWithCString(std::ptr::null(), s.as_ptr(), K_CF_STRING_ENCODING_UTF8)
        };
        (!r.is_null()).then_some(Self(r))
    }
}

impl Drop for Cf {
    fn drop(&mut self) {
        // SAFETY: we own one reference to a non-null CF object.
        unsafe { CFRelease(self.0) }
    }
}

/// An owned IOKit object, released on drop.
struct Io(IoObject);

impl Drop for Io {
    fn drop(&mut self) {
        // SAFETY: we own one reference to this IOKit object.
        unsafe { IOObjectRelease(self.0) };
    }
}

/// Lifetime I/O counters of one block storage driver (one physical or disk-image device).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DeviceIo {
    /// IORegistry entry id: stable while the device stays attached.
    pub id: u64,
    pub read_bytes: u64,
    pub written_bytes: u64,
}

/// Counters for every `IOBlockStorageDriver` (what `iostat` reports). Unlike
/// sysinfo's per-volume `Disks`, this counts each device once even when it
/// hosts several APFS volumes.
pub(crate) fn block_devices_io() -> Vec<DeviceIo> {
    let (Some(stats_key), Some(read_key), Some(write_key)) = (
        Cf::string(c"Statistics"),
        Cf::string(c"Bytes (Read)"),
        Cf::string(c"Bytes (Write)"),
    ) else {
        return Vec::new();
    };
    let mut devices = Vec::new();
    // SAFETY: standard IOKit iteration. IOServiceGetMatchingServices consumes
    // the matching dictionary; every object we get back is released by `Io`/`Cf`;
    // dictionary values are borrowed (Get rule) and type-checked before use.
    unsafe {
        let matching = IOServiceMatching(c"IOBlockStorageDriver".as_ptr());
        if matching.is_null() {
            return devices;
        }
        let mut iter: IoObject = 0;
        // Port 0 = kIOMainPortDefault.
        if IOServiceGetMatchingServices(0, matching, &mut iter) != 0 {
            return devices;
        }
        let iter = Io(iter);
        loop {
            let service = IOIteratorNext(iter.0);
            if service == 0 {
                break;
            }
            let service = Io(service);
            let mut id = 0u64;
            if IORegistryEntryGetRegistryEntryID(service.0, &mut id) != 0 {
                continue;
            }
            let stats =
                IORegistryEntryCreateCFProperty(service.0, stats_key.0, std::ptr::null(), 0);
            if stats.is_null() {
                continue;
            }
            let stats = Cf(stats);
            if CFGetTypeID(stats.0) != CFDictionaryGetTypeID() {
                continue;
            }
            let number = |key: &Cf| -> Option<u64> {
                let value = CFDictionaryGetValue(stats.0, key.0);
                if value.is_null() || CFGetTypeID(value) != CFNumberGetTypeID() {
                    return None;
                }
                let mut out = 0i64;
                (CFNumberGetValue(
                    value,
                    K_CF_NUMBER_SINT64_TYPE,
                    std::ptr::addr_of_mut!(out).cast(),
                ) != 0)
                    .then_some(out.max(0) as u64)
            };
            if let (Some(read_bytes), Some(written_bytes)) = (number(&read_key), number(&write_key))
            {
                devices.push(DeviceIo {
                    id,
                    read_bytes,
                    written_bytes,
                });
            }
        }
    }
    devices
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinfo_layout_matches_kernel() {
        let me = process(std::process::id()).expect("own process readable");
        assert_eq!(me.pid, std::process::id());
        assert_eq!(me.ppid, std::os::unix::process::parent_id());
        // SAFETY: geteuid has no preconditions.
        assert_eq!(me.uid, unsafe { libc::geteuid() });
        assert!(me.start_time > 1_600_000_000, "start {}", me.start_time);
        assert_eq!(me.stat, SRUN);
        assert!(!me.comm.is_empty());

        let launchd = process(1).expect("pid 1 readable without root");
        assert_eq!(
            (launchd.ppid, launchd.uid, launchd.comm.as_str()),
            (0, 0, "launchd")
        );
        assert!(launchd.start_time > 0 && launchd.start_time <= me.start_time);
    }

    #[test]
    fn missing_pid_is_none() {
        assert_eq!(process(i32::MAX as u32), None);
        assert_eq!(process(u32::MAX), None);
    }

    #[test]
    fn all_processes_lists_everyone_with_start_times() {
        let all = all_processes().unwrap();
        assert!(all.len() > 10);
        assert!(all.iter().any(|p| p.pid == std::process::id()));
        assert!(all.iter().any(|p| p.pid == 1));
        assert!(all.iter().all(|p| p.start_time > 0));
    }

    #[test]
    fn own_process_accounting_is_readable_but_roots_is_not() {
        let me = task_stats(std::process::id()).expect("own task info");
        assert!(me.cpu_time_ns > 0 && me.resident_bytes > 0 && me.running_threads >= 1);
        assert!(disk_io(std::process::id()).is_some());
        // SAFETY: getuid has no preconditions.
        if unsafe { libc::getuid() } != 0 {
            assert!(task_stats(1).is_none());
            assert!(disk_io(1).is_none());
        }
        assert_eq!(exe_path(1).as_deref(), Some("/sbin/launchd"));
    }

    #[test]
    fn cpu_time_is_in_nanoseconds() {
        let before = task_stats(std::process::id()).unwrap().cpu_time_ns;
        let start = std::time::Instant::now();
        let mut x = 0u64;
        while start.elapsed() < std::time::Duration::from_millis(200) {
            x = std::hint::black_box(x.wrapping_add(1));
        }
        let used = task_stats(std::process::id()).unwrap().cpu_time_ns - before;
        // ~200 ms of CPU on this thread (other test threads may add some).
        assert!(
            (150_000_000..2_000_000_000).contains(&used),
            "used {used} ns"
        );
    }

    #[test]
    fn block_devices_report_counters() {
        let devices = block_devices_io();
        assert!(!devices.is_empty(), "at least the boot disk");
        assert!(devices.iter().any(|d| d.read_bytes > 0));
    }

    #[test]
    fn procargs2_argv0_parsing() {
        let mut buf = 2i32.to_ne_bytes().to_vec();
        buf.extend_from_slice(b"/u/.local/share/claude/versions/2.1.336\0\0\0claude\0--resume\0");
        assert_eq!(parse_procargs2_argv0(&buf).as_deref(), Some("claude"));
        assert_eq!(parse_procargs2_argv0(&0i32.to_ne_bytes()), None);
        assert_eq!(parse_procargs2_argv0(b"\x01"), None);
    }

    #[test]
    fn argv0_of_own_process() {
        let me = argv0(std::process::id()).expect("own argv0 readable");
        assert!(!me.is_empty());
    }
}
