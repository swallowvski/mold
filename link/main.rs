//! The `mold-link` executable for Windows PE/COFF linking.
//!
//! The COFF backend owns the driver and all link passes. This entry point
//! selects the process-wide allocator and hands control to the driver.

// Select mimalloc in the executable so other callers of the backend can
// choose their own global allocator.
#[cfg(not(feature = "system-allocator"))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    mold_coff::driver::main();
}
