//! Vector kernels that need instructions beyond those every supported CPU
//! has. The CPU is detected at run time, and each kernel has a portable
//! version giving the same results, which the tests compare it with.
//!
//! With the feature `python`, the crate also reads and gives tables through the
//! Arrow C stream interface, whose structures are raw pointers.
//!
//! This is the only crate of the workspace allowed to use unsafe code. Its
//! public functions are safe for any input.

mod ahead;
#[cfg(feature = "python")]
pub mod arrow;
mod bits;
mod codes;
mod heap;
mod near;

pub use ahead::read_ahead;
pub use bits::{SIGNATURES, exclusive_bits};
pub use codes::{
    CodeGroup, FIRST_CODES, GROUP, Hit, QueryCodes, RowCodes, SECOND_CODES, SHARED_CODES, scan,
    scan_is_fast,
};
pub use heap::release_free_memory;
pub use near::{Near, Tagged, keep_near};
