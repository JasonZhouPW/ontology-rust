//! Offline integration experiment for Wagon's embedded validator stage only.
use wasmparser::{OperatorValidatorConfig, ValidatingParserConfig};

fn wagon_policy(code: &[u8]) -> bool {
    // Match wagon v0.4.2/validate/rust-wasm-validate, including the order.
    if wasmi::Module::from_buffer(code)
        .and_then(|module| module.deny_floating_point())
        .is_err()
    {
        return false;
    }
    let config = ValidatingParserConfig {
        operator_config: OperatorValidatorConfig {
            enable_threads: false,
            enable_reference_types: false,
            enable_simd: false,
            enable_bulk_memory: false,
            enable_multi_value: false,
            deterministic_only: true,
        },
    };
    wasmparser::validate(code, Some(config)).is_ok()
}

/// Returns 0 for acceptance, 1 for rejection, and 2 for a caught Rust panic.
///
/// # Safety
/// For the duration of this synchronous call, the caller must supply a readable,
/// immutable range of `len` bytes. No pointer is retained or freed by Rust.
#[no_mangle]
pub unsafe extern "C" fn ont_wagon_validate(data: *const u8, len: usize) -> i32 {
    if data.is_null() || len == 0 || len > 512 * 1024 {
        return 1;
    }
    let bytes = unsafe { std::slice::from_raw_parts(data, len) };
    match std::panic::catch_unwind(|| wagon_policy(bytes)) {
        Ok(true) => 0,
        Ok(false) => 1,
        Err(_) => 2,
    }
}
