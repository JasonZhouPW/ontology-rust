// Read-only local execution with an explicit subset of the Ontology host ABI.
use super::NodeResult;
use crate::{deploy, Reader};
use parity_wasm::elements::{ExportEntry, Internal};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use wasmi_runtime::{
    Caller, Config, Engine, Error, Linker, Memory, Module, Store, StoreLimits, StoreLimitsBuilder,
};

const FUEL: u64 = 1_000_000;
const IO_LIMIT: usize = 1 << 20;

struct Host {
    input: Vec<u8>,
    output: Vec<u8>,
    call_output: Vec<u8>,
    limits: StoreLimits,
    height: u32,
    timestamp: u32,
}

fn memory(ctx: &Caller<Host>) -> Result<Memory, Error> {
    ctx.get_export("memory")
        .and_then(|e| e.into_memory())
        .ok_or_else(|| Error::new("missing contract memory"))
}
fn copy_cost(ctx: &mut Caller<Host>, len: usize) -> Result<(), Error> {
    if len > IO_LIMIT {
        return Err(Error::new("host I/O limit"));
    }
    let left = ctx
        .get_fuel()?
        .checked_sub(len.div_ceil(32) as u64 + 1)
        .ok_or_else(|| Error::new("host fuel exhausted"))?;
    ctx.set_fuel(left)
}
// Wasm i32 pointers and lengths are unsigned bit patterns. Slice twice so
// there is no pointer + length arithmetic to wrap, including on 32-bit hosts.
fn guest_bytes<'a>(ctx: &'a mut Caller<Host>, ptr: i32, size: i32) -> Result<&'a [u8], Error> {
    let size = size as u32 as usize;
    copy_cost(ctx, size)?;
    read_range(memory(ctx)?.data(&*ctx), ptr, size)
}

fn read_range(bytes: &[u8], ptr: i32, len: usize) -> Result<&[u8], Error> {
    bytes
        .get(ptr as u32 as usize..)
        .and_then(|tail| tail.get(..len))
        .ok_or_else(|| Error::new("invalid memory read"))
}

pub fn deployed_code(raw: &[u8]) -> NodeResult<&[u8]> {
    let mut r = Reader { rest: raw };
    if r.take(2)? != [0, 0xd0] {
        return Err("expected Deploy transaction".into());
    }
    r.take(4 + 8 + 8 + 20)?;
    deploy::decode(&mut r)?
        .1
        .ok_or_else(|| "expected WASM Deploy".into())
}

pub fn execute(code: &[u8], input: Vec<u8>, (height, timestamp): (u32, u32)) -> NodeResult<Value> {
    if code.len() > 512 << 10 || input.len() > IO_LIMIT {
        return Err("VM input limit".into());
    }
    deploy::validate_wasm(code)?;
    let mut module: parity_wasm::elements::Module = parity_wasm::deserialize_buffer(code)?;
    // The deployed ABI only exports invoke. Expose memory in the in-process copy to the host.
    if module
        .memory_section()
        .is_some_and(|s| !s.entries().is_empty())
    {
        module
            .export_section_mut()
            .ok_or("missing export")?
            .entries_mut()
            .push(ExportEntry::new("memory".into(), Internal::Memory(0)));
    }
    let bytes = parity_wasm::serialize(module)?;
    let mut config = Config::default();
    config.consume_fuel(true);
    let engine = Engine::new(&config);
    let module = Module::new(&engine, &bytes[..])?;
    let mut linker = Linker::<Host>::new(&engine);
    linker.func_wrap("env", "ontio_timestamp", |ctx: Caller<Host>| {
        i64::from(ctx.data().timestamp)
    })?;
    linker.func_wrap("env", "ontio_block_height", |ctx: Caller<Host>| {
        ctx.data().height as i32
    })?;
    linker.func_wrap("env", "ontio_input_length", |ctx: Caller<Host>| {
        ctx.data().input.len() as i32
    })?;
    linker.func_wrap(
        "env",
        "ontio_get_input",
        |mut ctx: Caller<Host>, ptr: i32| -> Result<(), Error> {
            let len = ctx.data().input.len();
            copy_cost(&mut ctx, len)?;
            let (bytes, host) = memory(&ctx)?.data_and_store_mut(&mut ctx);
            bytes
                .get_mut(ptr as u32 as usize..)
                .and_then(|tail| tail.get_mut(..len))
                .ok_or_else(|| Error::new("invalid input destination"))?
                .copy_from_slice(&host.input);
            Ok(())
        },
    )?;
    linker.func_wrap(
        "env",
        "ontio_return",
        |mut ctx: Caller<Host>, ptr: i32, size: i32| -> Result<(), Error> {
            let output = guest_bytes(&mut ctx, ptr, size)?.to_vec();
            ctx.data_mut().output = output;
            Err(Error::i32_exit(0))
        },
    )?;
    linker.func_wrap(
        "env",
        "ontio_sha256",
        |mut ctx: Caller<Host>, ptr: i32, size: i32, dst: i32| -> Result<(), Error> {
            let hash = Sha256::digest(guest_bytes(&mut ctx, ptr, size)?);
            memory(&ctx)?
                .write(&mut ctx, dst as u32 as usize, &hash)
                .map_err(|_| Error::new("invalid hash destination"))
        },
    )?;
    linker.func_wrap(
        "env",
        "ontio_call_contract",
        |mut ctx: Caller<Host>, address_ptr: i32, input_ptr: i32, len: i32| -> Result<i32, Error> {
            let addr: [u8; 20] = guest_bytes(&mut ctx, address_ptr, 20)?
                .try_into()
                .map_err(|_| Error::new("invalid contract address"))?;
            let (height, time) = (ctx.data().height, ctx.data().timestamp);
            let mut r = Reader {
                rest: guest_bytes(&mut ctx, input_ptr, len)?,
            };
            r.byte().map_err(Error::new)?;
            let method = std::str::from_utf8(r.blob().map_err(Error::new)?)
                .map_err(|_| Error::new("invalid native method"))?;
            let args = r.blob().map_err(Error::new)?;
            let result = super::native::query(addr, method, args, height, time)
                .map_err(|err| Error::new(err.to_string()))?;
            let size = result.len() as i32;
            ctx.data_mut().call_output = result;
            Ok(size)
        },
    )?;
    linker.func_wrap("env", "ontio_call_output_length", |ctx: Caller<Host>| {
        ctx.data().call_output.len() as i32
    })?;
    linker.func_wrap(
        "env",
        "ontio_get_call_output",
        |mut ctx: Caller<Host>, ptr: i32| -> Result<(), Error> {
            let len = ctx.data().call_output.len();
            copy_cost(&mut ctx, len)?;
            let (bytes, host) = memory(&ctx)?.data_and_store_mut(&mut ctx);
            bytes
                .get_mut(ptr as u32 as usize..)
                .and_then(|tail| tail.get_mut(..len))
                .ok_or_else(|| Error::new("invalid call output destination"))?
                .copy_from_slice(&host.call_output);
            Ok(())
        },
    )?;
    // A deployment may import stateful services even for a pure metadata method.
    // Fail at the first unsupported call so no invented ledger state enters the result.
    let mut seen = std::collections::HashSet::new();
    for import in module.imports() {
        let name = import.name();
        if matches!(
            name,
            "ontio_timestamp"
                | "ontio_block_height"
                | "ontio_input_length"
                | "ontio_get_input"
                | "ontio_return"
                | "ontio_sha256"
                | "ontio_call_contract"
                | "ontio_call_output_length"
                | "ontio_get_call_output"
        ) || !seen.insert(name)
        {
            continue;
        }
        let message = format!("unsupported host call {name}");
        linker.func_new(
            "env",
            name,
            import.ty().func().ok_or("invalid host type")?.clone(),
            move |_, _, _| Err(Error::new(message.clone())),
        )?;
    }
    let limits = StoreLimitsBuilder::new()
        .memory_size(16 << 20)
        .table_elements(4096)
        .build();
    let mut store = Store::new(
        &engine,
        Host {
            input,
            output: Vec::new(),
            call_output: Vec::new(),
            limits,
            height,
            timestamp,
        },
    );
    store.limiter(|h| &mut h.limits);
    store.set_fuel(FUEL)?;
    let instance = linker
        .instantiate(&mut store, &module)?
        .ensure_no_start(&mut store)?;
    if let Err(err) = instance
        .get_typed_func::<(), ()>(&store, "invoke")?
        .call(&mut store, ())
    {
        if err.i32_exit_status() != Some(0) {
            return Err(err.into());
        }
    }
    Ok(
        json!({"height":height,"output":hex::encode(&store.data().output),"fuel_used":FUEL-store.get_fuel()?}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn historical_contract_call_after_trap() {
        let raw = include_bytes!("../../testdata/16720441.bin");
        let header = crate::read_header(&mut Reader { rest: raw }).unwrap();
        let context = (header.height, header.timestamp);
        let block = crate::verify_block(raw).unwrap();
        let (_, range) = block
            .transactions
            .into_iter()
            .find(|(tx, _)| {
                crate::display(tx.hash)
                    == "2b7cf00949b0e276260e0e8f35cad502689abee8c454d5787c2105069cfbeba8"
            })
            .unwrap();
        let code = deployed_code(&raw[range]).unwrap();
        let error = execute(code, b"\x0btotalSupply".to_vec(), context).unwrap_err();
        assert!(
            error.to_string().contains("unsupported host call"),
            "{error}"
        );
        let result = execute(code, b"\x04name".to_vec(), context).unwrap();
        assert_eq!(result["output"], hex::encode(b"\x0aStaked ONT"));
    }

    #[test]
    fn linear_memory_ranges() {
        let bytes = [1, 2, 3];
        assert_eq!(read_range(&bytes, 2, 1).unwrap(), &[3]);
        assert!(read_range(&bytes, 3, 0).unwrap().is_empty());
        assert!(read_range(&bytes, 3, 1).is_err());
        assert!(read_range(&bytes, -1, 1).is_err());
        assert!(read_range(&bytes, 1, usize::MAX).is_err());
    }
}
