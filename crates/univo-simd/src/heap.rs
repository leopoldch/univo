//! Memory the allocator keeps once it is freed.
//!
//! The allocator of glibc gives memory back from the end of a heap only, and
//! each thread that allocated has a heap: after a large report, hundreds of
//! megabytes stay in the process that no record uses, and that other
//! allocators, Python's among them, cannot use either.

/// Gives the free pages of the heap back to the system, where the allocator
/// does not do it by itself. It reads every heap, about 60 ms for a gigabyte:
/// for the end of a large piece of work.
pub fn release_free_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        #[allow(unsafe_code)]
        // SAFETY: the declaration is that of malloc_trim(3), in glibc since
        // 2.0. The function takes the lock of each heap and only drops pages
        // that no allocation holds, so it may run beside any other thread. It
        // accepts any argument, and its result says whether pages were given.
        unsafe {
            unsafe extern "C" {
                fn malloc_trim(pad: usize) -> std::ffi::c_int;
            }
            malloc_trim(0);
        }
    }
}

#[cfg(test)]
mod tests {
    /// Resident memory of the process, in bytes.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn resident() -> usize {
        let status = std::fs::read_to_string("/proc/self/statm").unwrap();
        let pages = status.split_whitespace().nth(1).unwrap();
        pages.parse::<usize>().unwrap() * 4096
    }

    #[test]
    fn what_is_still_held_is_kept() {
        let mut held: Vec<Vec<usize>> = (0..200_000).map(|n| vec![n; 40]).collect();
        // One in a hundred stays, on pages of its own heap.
        let mut number = 0;
        held.retain(|_| {
            number += 1;
            number % 100 == 0
        });
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        let before = resident();
        super::release_free_memory();
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        assert!(resident() + (20 << 20) < before);
        for (place, values) in held.iter().enumerate() {
            assert_eq!(values, &vec![place * 100 + 99; 40]);
        }
    }
}
