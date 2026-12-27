//! Reads of memory begun before their value is needed.

/// Begins to bring `values[index]` closer to the CPU, so that several reads
/// from far places wait together and not one after the other. It changes no
/// result: nothing happens out of bounds, nor on other CPUs than x86-64.
#[inline]
pub fn read_ahead<T>(values: &[T], index: usize) {
    #[cfg(target_arch = "x86_64")]
    if let Some(value) = values.get(index) {
        use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
        // SAFETY: every x86-64 CPU has SSE, and the instruction is a hint: it
        // reads nothing the program sees and never faults. The address is
        // moreover that of a live reference.
        #[allow(unsafe_code)]
        unsafe {
            _mm_prefetch::<_MM_HINT_T0>(std::ptr::from_ref(value).cast());
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (values, index);
}

#[cfg(test)]
mod tests {
    use super::read_ahead;

    #[test]
    fn any_index_is_accepted_and_nothing_changes() {
        let values = [1u32, 2, 3];
        for index in [0, 2, 3, usize::MAX] {
            read_ahead(&values, index);
            read_ahead::<u128>(&[], index);
        }
        read_ahead(&[(); 3], 1);
        assert_eq!(values, [1, 2, 3]);
    }
}
