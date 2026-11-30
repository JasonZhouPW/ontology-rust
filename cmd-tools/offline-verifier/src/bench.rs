use super::{transaction, verify, Reader, Result};
use std::{fs, hint::black_box, time::Instant};

pub fn run(args: &[std::ffi::OsString]) -> Result<()> {
    let [mode, rounds, file] = args else {
        return Err("expected MODE REPEATS PACK");
    };
    let block = match mode.to_str() {
        Some("block") => true,
        Some("tx") => false,
        _ => return Err("unknown benchmark mode"),
    };
    let rounds = rounds
        .to_str()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .ok_or("invalid repetitions")?;
    let data = fs::read(file).map_err(|_| "cannot read benchmark pack")?;
    let mut r = Reader { rest: &data };
    let mut samples = Vec::new();
    while !r.rest.is_empty() {
        let height = r.u32()?;
        let size = r.u32()? as usize;
        samples.push((height, r.take(size)?));
    }
    let start = Instant::now();
    for _ in 0..rounds {
        for &(height, raw) in &samples {
            if block {
                black_box(verify(raw)?);
            } else {
                let mut r = Reader { rest: raw };
                black_box(transaction(&mut r, height)?);
                if !r.rest.is_empty() {
                    return Err("trailing bytes");
                }
            }
        }
    }
    println!("{}", start.elapsed().as_nanos());
    Ok(())
}
