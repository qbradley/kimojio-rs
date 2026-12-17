// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

/// Returns the logical CPU the calling thread is running on.
///
/// Unless the thread is pinned, it may migrate immediately after the read.
#[inline]
pub fn current_cpu_id() -> usize {
    #[cfg(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64"))]
    if let Some(cpu) = rseq::current_cpu() {
        return cpu;
    }

    rustix::thread::sched_getcpu()
}

#[cfg(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64"))]
mod rseq {
    use std::sync::LazyLock;

    static CPU_ID_OFFSET: LazyLock<Option<isize>> = LazyLock::new(|| unsafe {
        // These immutable data symbols are absent on older glibc.
        let size = libc::dlsym(libc::RTLD_DEFAULT, c"__rseq_size".as_ptr()).cast::<libc::c_uint>();
        let offset = libc::dlsym(libc::RTLD_DEFAULT, c"__rseq_offset".as_ptr()).cast::<isize>();
        cpu_id_offset(*size.as_ref()?, *offset.as_ref()?)
    });

    fn cpu_id_offset(size: libc::c_uint, offset: isize) -> Option<isize> {
        // The original active ABI is 20 bytes, not its padded allocation of 32.
        // cpu_id follows the four-byte cpu_id_start field.
        if size < 20 || offset % 4 != 0 {
            return None;
        }
        offset.checked_add(4)
    }

    #[inline]
    pub(super) fn current_cpu() -> Option<usize> {
        let offset = (*CPU_ID_OFFSET)? as i64;
        let cpu: i32;
        // FS is the calling thread's thread pointer. The kernel can change
        // cpu_id between any two loads, so this asm must not be `pure`.
        unsafe {
            core::arch::asm!(
                "mov {cpu:e}, dword ptr fs:[{offset}]",
                cpu = out(reg) cpu,
                offset = in(reg) offset,
                options(readonly, nostack, preserves_flags),
            );
        }
        usize::try_from(cpu).ok()
    }

    #[test]
    fn recognizes_active_rseq_sizes_and_signed_offsets() {
        assert_eq!(cpu_id_offset(0, 64), None);
        assert_eq!(cpu_id_offset(19, 64), None);
        assert_eq!(cpu_id_offset(20, -64), Some(-60));
        assert_eq!(cpu_id_offset(32, 64), Some(68));
    }
}

#[test]
fn follows_thread_affinity() {
    use rustix::thread::{CpuSet, sched_getaffinity, sched_setaffinity};

    std::thread::spawn(|| {
        let allowed = sched_getaffinity(None).unwrap();
        let cpus = (0..CpuSet::MAX_CPU).filter(|&cpu| allowed.is_set(cpu));
        for cpu in cpus.take(2) {
            let mut pinned = CpuSet::new();
            pinned.set(cpu);
            sched_setaffinity(None, &pinned).unwrap();
            assert_eq!(current_cpu_id(), cpu);
        }
    })
    .join()
    .unwrap();
}
