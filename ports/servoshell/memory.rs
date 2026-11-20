/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Process memory figures used to keep the browser under its memory budget.

/// Physical footprint of this process in bytes (what Activity Monitor shows on macOS).
#[cfg(target_os = "macos")]
pub(crate) fn footprint() -> Option<u64> {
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

#[cfg(not(any(target_os = "macos", all(target_os = "linux", not(target_env = "ohos")))))]
pub(crate) fn footprint() -> Option<u64> {
    None
}

/// Installed physical memory in bytes.
#[cfg(unix)]
pub(crate) fn physical_memory() -> Option<u64> {
    // SAFETY: sysconf has no preconditions.
    let (pages, page_size) =
        unsafe { (libc::sysconf(libc::_SC_PHYS_PAGES), libc::sysconf(libc::_SC_PAGESIZE)) };
    (pages > 0 && page_size > 0).then(|| pages as u64 * page_size as u64)
}

#[cfg(not(unix))]
pub(crate) fn physical_memory() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    #[test]
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn footprint_is_plausible() {
        let footprint = super::footprint().unwrap();
        let physical = super::physical_memory().unwrap();
        assert!(footprint > 1 << 20 && footprint < physical);
    }
}
