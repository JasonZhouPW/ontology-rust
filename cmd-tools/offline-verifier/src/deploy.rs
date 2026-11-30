use super::{Reader, Result};
use parity_wasm::elements::{External, Internal, Module, Type, ValueType};
use wasmparser::{OperatorValidatorConfig, ValidatingParserConfig};

// Function signatures exported by Ontology's wasmvm.NewHostModule.
fn host(name: &str) -> Option<(usize, Option<ValueType>)> {
    use ValueType::{I32, I64};
    Some(match name.strip_prefix("ontio_")? {
        "timestamp" => (0, Some(I64)),
        "block_height" | "input_length" | "call_output_length" => (0, Some(I32)),
        "self_address" | "caller_address" | "entry_address" | "get_input" | "get_call_output" => {
            (1, None)
        }
        "check_witness" | "current_blockhash" | "current_txhash" => (1, Some(I32)),
        "return" | "notify" | "debug" | "storage_delete" | "panic" => (2, None),
        "call_contract" => (3, Some(I32)),
        "storage_read" => (5, Some(I32)),
        "storage_write" => (4, None),
        "contract_create" | "contract_migrate" => (14, Some(I32)),
        "contract_destroy" => (0, None),
        "sha256" => (3, None),
        _ => return None,
    })
}
pub fn validate_wasm(code: &[u8]) -> Result<()> {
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
    wasmparser::validate(code, Some(config)).map_err(|_| "invalid deterministic WASM")?;
    let module: Module = parity_wasm::deserialize_buffer(code).map_err(|_| "invalid module")?;
    if module.start_section().is_some() {
        return Err("unexpected WASM start");
    }
    let exports = module
        .export_section()
        .ok_or("missing WASM exports")?
        .entries();
    let [invoke] = exports else {
        return Err("expected a single WASM export");
    };
    let Internal::Function(index) = invoke.internal() else {
        return Err("expected function export");
    };
    if invoke.field() != "invoke" {
        return Err("missing invoke export");
    }
    let types = module.type_section().ok_or("missing WASM types")?.types();
    let mut functions = Vec::new();
    if let Some(imports) = module.import_section() {
        for entry in imports.entries() {
            let External::Function(i) = entry.external() else {
                return Err("invalid host import");
            };
            let (params, result) = host(entry.field())
                .filter(|_| entry.module() == "env")
                .ok_or("unknown host import")?;
            let Some(Type::Function(sig)) = types.get(*i as usize) else {
                return Err("unknown host function type");
            };
            if sig.params().len() != params
                || sig.params().iter().any(|t| *t != ValueType::I32)
                || sig.return_type() != result
            {
                return Err("wrong host import signature");
            }
            functions.push(*i);
        }
    }
    if let Some(section) = module.function_section() {
        functions.extend(section.entries().iter().map(|f| f.type_ref()));
    }
    let ty = *functions
        .get(*index as usize)
        .ok_or("invalid invoke index")?;
    let Some(Type::Function(sig)) = types.get(ty as usize) else {
        return Err("invalid invoke type");
    };
    if !sig.params().is_empty() || sig.return_type().is_some() {
        return Err("expected invoke()");
    }
    wasmi::Module::from_parity_wasm_module(module)
        .and_then(|m| m.deny_floating_point())
        .map_err(|_| "invalid WASM code")
}
pub fn decode<'a>(reader: &mut Reader<'a>) -> Result<(&'static str, Option<&'a [u8]>)> {
    let code = reader.blob()?;
    let flag = reader.byte()?;
    for limit in [252, 252, 252, 252, 65536] {
        if reader.blob()?.len() > limit {
            return Err("deploy metadata too long");
        }
    }
    match flag {
        0 | 1 if code.len() <= 1 << 20 => Ok(("deploy-neo", None)),
        3 if code.len() <= 512 << 10 => Ok(("deploy-wasm", Some(code))),
        _ => Err("invalid deploy code size or VM flag"),
    }
}

#[cfg(test)]
mod tests {
    use super::validate_wasm;
    #[test]
    fn requires_unique_invoke_entry() {
        // (module (func (export "invoke")))
        let mut code =
            hex::decode("0061736d0100000001040160000003020100070a0106696e766f6b6500000a040102000b")
                .unwrap();
        validate_wasm(&code).unwrap();
        let name = code.windows(6).position(|w| w == b"invoke").unwrap();
        code[name] = b'x';
        assert!(validate_wasm(&code).is_err());
    }
}
