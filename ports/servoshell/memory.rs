/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Process memory figures used to keep the browser under its memory budget.

/// Physical footprint in bytes (what Activity Monitor shows) of this process and its content
/// processes, so that the memory budget also holds with site isolation.
#[cfg(target_os = "macos")]
pub(crate) fn footprint() -> Option<u64> {
    let own = own_footprint()?;
    let mut pids = [0 as libc::c_int; 512];
    // SAFETY: the buffer is writable and its size in bytes is passed.
    let count = unsafe {
        libc::proc_listchildpids(
            libc::getpid(),
            pids.as_mut_ptr().cast(),
            std::mem::size_of_val(&pids) as libc::c_int,
        )
    };
    let children = pids.get(..count.max(0) as usize).unwrap_or(&pids);
    Some(own + children.iter().filter_map(|&pid| child_footprint(pid)).sum::<u64>())
}

#[cfg(target_os = "macos")]
fn child_footprint(pid: libc::c_int) -> Option<u64> {
    let mut info = std::mem::MaybeUninit::<libc::rusage_info_v2>::zeroed();
    // SAFETY: `info` is a writable rusage_info_v2, the flavor asked for.
    let result =
        unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, info.as_mut_ptr().cast()) };
    // SAFETY: zero-initialized and filled by the call on success.
    (result == 0).then(|| unsafe { info.assume_init() }.ri_phys_footprint)
}

#[cfg(target_os = "macos")]
fn own_footprint() -> Option<u64> {
    use mach2::kern_return::KERN_SUCCESS;
    use mach2::task::task_info;
    use mach2::task_info::{TASK_VM_INFO, task_vm_info};
    use mach2::traps::mach_task_self;
    use mach2::vm_types::natural_t;

    let mut info = task_vm_info::default();
    let mut count = (size_of::<task_vm_info>() / size_of::<natural_t>()) as u32;
    // SAFETY: `info` is a correctly sized, writable task_vm_info and `count` matches it.
    let result = unsafe {
        task_info(
            mach_task_self(),
            TASK_VM_INFO,
            std::ptr::from_mut(&mut info).cast(),
            std::ptr::from_mut(&mut count),
        )
    };
    (result == KERN_SUCCESS).then_some(info.phys_footprint)
}

/// Anonymous resident memory of this process in bytes.
#[cfg(all(target_os = "linux", not(target_env = "ohos")))]
pub(crate) fn footprint() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with("RssAnon:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib * 1024)
}

/// Private bytes of this process ("Memory" in Task Manager's Details tab).
#[cfg(windows)]
#[expect(unsafe_code)]
pub(crate) fn footprint() -> Option<u64> {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let mut counters = PROCESS_MEMORY_COUNTERS_EX {
        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };
    // SAFETY: `counters` is writable and its size is passed; the pseudo handle needs no closing.
    let ok = unsafe {
        K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            std::ptr::from_mut(&mut counters).cast::<PROCESS_MEMORY_COUNTERS>(),
            counters.cb,
        )
    };
    (ok != 0).then_some(counters.PrivateUsage as u64)
}

#[cfg(not(any(
    target_os = "macos",
    windows,
    all(target_os = "linux", not(target_env = "ohos"))
)))]
pub(crate) fn footprint() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    #[test]
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn footprint_is_plausible() {
        let footprint = super::footprint().unwrap();
        let physical = servo_allocator::physical_memory().unwrap();
        // A test process this small can hold less than 1 MiB of anonymous memory on Linux.
        assert!(footprint > 0 && footprint < physical);
    }
}
