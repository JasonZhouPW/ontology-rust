use super::*;
// Track physical writes, including equal-value rewrites and deletes. Go hashes
// the write set, so comparing two balance snapshots alone loses information.
struct TokenCache<'a> {
    state: &'a mut Storage,
    touched: Option<&'a mut BTreeSet<Vec<u8>>>,
}
impl std::ops::Deref for TokenCache<'_> {
    type Target = Storage;
    fn deref(&self) -> &Storage {
        self.state
    }
}
impl TokenCache<'_> {
    fn insert(&mut self, k: Vec<u8>, v: Vec<u8>) {
        if let Some(keys) = &mut self.touched {
            keys.insert(k.clone());
        }
        self.state.insert(k, v);
    }
    fn remove(&mut self, k: &[u8]) {
        if let Some(keys) = &mut self.touched {
            keys.insert(k.to_vec());
        }
        self.state.remove(k);
    }
}
const SCALE: u128 = 1_000_000_000;
const ONT: u8 = 1;
const ONG: u8 = 2;
const GOV: u8 = 7;
const GENESIS: u32 = 1_530_316_800;
const YEAR: u32 = 31_536_000;
const OLD_RATES: [u8; 18] = [5, 4, 3, 3, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1];
const NEW_RATES: [u8; 19] = [5, 4, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1];
fn supply(id: u8) -> u128 {
    if id == ONT {
        SCALE * SCALE
    } else {
        SCALE * SCALE * SCALE
    }
}
pub(in crate::node) fn account(id: u8, a: &Address) -> Vec<u8> {
    key(id, &[a])
}
pub(in crate::node) fn allowance(id: u8, from: &Address, to: &Address) -> Vec<u8> {
    key(id, &[from, to])
}
fn decode_balance(raw: &[u8]) -> NodeResult<u128> {
    let (version, bytes) = value(raw)?;
    if version == 0 {
        Ok(u128::from(Reader { rest: bytes }.u64()?) * SCALE)
    } else {
        unsigned(bytes)
    }
}
fn balance(s: &Storage, k: &[u8]) -> NodeResult<u128> {
    s.get(k).map(|b| decode_balance(b)).unwrap_or(Ok(0))
}
pub(in crate::node) fn balances(
    s: &Storage,
    owner: &Address,
    v2: bool,
) -> NodeResult<(u128, u128)> {
    let unit = if v2 { 1 } else { SCALE };
    Ok((
        balance(s, &account(ONT, owner))? / unit,
        balance(s, &account(ONG, owner))? / unit,
    ))
}
pub(in crate::node) fn allowance_amount(
    s: &Storage,
    id: u8,
    from: &Address,
    to: &Address,
    v2: bool,
) -> NodeResult<u128> {
    let amount = balance(s, &allowance(id, from, to))?;
    Ok(if v2 { amount } else { amount / SCALE })
}
fn put(s: &mut TokenCache, k: Vec<u8>, n: u128) -> NodeResult<()> {
    let raw = if n.is_multiple_of(SCALE) {
        item(0, &u64::try_from(n / SCALE)?.to_le_bytes())
    } else {
        item(1, &neo(n))
    };
    s.insert(k, raw);
    Ok(())
}
fn debit(s: &mut TokenCache, k: Vec<u8>, amount: u128) -> NodeResult<u128> {
    let old = balance(s, &k)?;
    let new = old
        .checked_sub(amount)
        .ok_or("insufficient balance or allowance")?;
    if new == 0 {
        s.remove(&k);
    } else {
        put(s, k, new)?;
    }
    Ok(old)
}
fn notify(c: &mut Context, id: u8, from: &Address, to: &Address, n: u128) -> NodeResult<()> {
    let mut event = vec![
        json!("transfer"),
        json!(super::super::projection::address(from)),
        json!(super::super::projection::address(to)),
        json!(u64::try_from(n / SCALE)?),
    ];
    if !n.is_multiple_of(SCALE) {
        event.push(json!((n % SCALE) as u64))
    }
    c.notify(id, Value::Array(event));
    Ok(())
}
fn move_funds(
    s: &mut TokenCache,
    id: u8,
    from: &Address,
    to: &Address,
    n: u128,
) -> NodeResult<(u128, u128)> {
    let old_from = debit(s, account(id, from), n)?;
    let dest = account(id, to);
    let old_to = balance(s, &dest)?;
    put(s, dest, old_to.checked_add(n).ok_or("balance overflow")?)?;
    Ok((old_from, old_to))
}
fn accrued(start: u32, end: u32, rates: &[u8]) -> u128 {
    rates
        .iter()
        .enumerate()
        .map(|(i, rate)| {
            let lo = i as u32 * YEAR;
            u128::from(end.min(lo + YEAR).saturating_sub(start.max(lo))) * u128::from(*rate)
        })
        .sum()
}
fn holder_accrual(whole_ont: u128, start: u32, end: u32, cutoff: u32) -> NodeResult<u128> {
    accrued(start, end.min(cutoff), &OLD_RATES)
        .checked_mul(whole_ont)
        .ok_or_else(|| "ONG accrual overflow".into())
}

fn offset(s: &Storage, key: &[u8]) -> NodeResult<u32> {
    Ok(stored(s, key)?
        .map(|v| Reader { rest: v }.u32())
        .transpose()?
        .unwrap_or(0))
}

pub(in crate::node) fn offset_key(owner: &Address) -> Vec<u8> {
    key(ONT, &[b"unboundTimeOffset", owner])
}

pub(in crate::node) fn grant(s: &Storage, owner: &Address, now: u64) -> NodeResult<u128> {
    let cutoff = crate::network().holder_deadline;
    let end = now.min(u64::from(cutoff)) as u32;
    holder_accrual(
        balance(s, &account(ONT, owner))? / SCALE,
        offset(s, &offset_key(owner))?,
        end.saturating_sub(GENESIS),
        cutoff - GENESIS,
    )
}

fn unbind(s: &mut TokenCache, c: &mut Context, holder: Option<(&Address, u128)>) -> NodeResult<()> {
    let Some(end) = c.time.checked_sub(GENESIS).filter(|&x| x > 0) else {
        return Ok(());
    };
    let k = match holder {
        Some((a, _)) => key(ONT, &[b"unboundTimeOffset", a]),
        None => key(ONT, &[b"unboundTimeOffset"]),
    };
    let start = offset(s, &k)?;
    if end == start || (end < start && c.preexec) {
        return Ok(());
    }
    if end < start {
        return Err("unbinding timestamp precedes stored offset".into());
    }
    let cutoff = c.network.holder_deadline - GENESIS;
    let reserve = address(ONT);
    match holder {
        Some((a, old)) if old / SCALE > 0 => {
            let amount = holder_accrual(old / SCALE, start, end, cutoff)?
                .checked_mul(SCALE)
                .ok_or("ONG accrual overflow")?;
            let k = allowance(ONG, &reserve, a);
            let available = balance(s, &k)?
                .checked_add(amount)
                .filter(|v| *v <= supply(ONG))
                .ok_or("ONG allowance exceeds supply")?;
            put(s, k.clone(), available)?;
            if end > cutoff && a != &address(GOV) && available != 0 {
                debit(s, k, available)?;
                move_funds(s, ONG, &reserve, a, available)?;
                notify(c, ONG, &reserve, a, available)?;
            }
        }
        None => {
            // Go ends governance release when the combined schedules reach 800 million ONG.
            let total = accrued(0, cutoff, &OLD_RATES) + accrued(cutoff, 19 * YEAR, &NEW_RATES);
            let deadline = 19 * YEAR - u32::try_from(total - 800_000_000)?;
            let n = accrued(start.max(cutoff), end.min(deadline), &NEW_RATES) * SCALE * SCALE;
            if n > 0 {
                move_funds(s, ONG, &reserve, &address(GOV), n)?;
                notify(c, ONG, &reserve, &address(GOV), n)?;
            }
        }
        _ => {}
    }
    s.insert(k, item(0, &end.to_le_bytes()));
    Ok(())
}
fn amount(r: &mut Reader, id: u8, v2: bool, wrap: bool) -> NodeResult<u128> {
    let bytes = magnitude(r.blob()?)?;
    let n = if v2 {
        unsigned_magnitude(bytes)?
    } else {
        let b = if wrap {
            &bytes[..bytes.len().min(8)]
        } else {
            bytes
        };
        u128::from(u64::try_from(unsigned_magnitude(b)?)?) * SCALE
    };
    if n > supply(id) {
        return Err("token amount exceeds supply".into());
    }
    Ok(n)
}
fn unsigned_magnitude(b: &[u8]) -> NodeResult<u128> {
    let mut out = [0; 16];
    out.get_mut(..b.len())
        .ok_or("token amount exceeds u128")?
        .copy_from_slice(b);
    Ok(u128::from_le_bytes(out))
}
fn transfer(
    s: &mut TokenCache,
    c: &mut Context,
    id: u8,
    from: &Address,
    to: &Address,
    n: u128,
) -> NodeResult<()> {
    let (old_from, old_to) = move_funds(s, id, from, to, n)?;
    if id == ONT {
        unbind(s, c, Some((from, old_from)))?;
        unbind(s, c, Some((to, old_to)))?;
    }
    notify(c, id, from, to, n)
}
fn run(
    s: &mut TokenCache,
    c: &mut Context,
    id: u8,
    method: &str,
    r: &mut Reader,
) -> NodeResult<Vec<u8>> {
    let v2 = method.ends_with("V2");
    let supply_key = key(id, &[b"totalSupply"]);
    let report = |n: u128| neo(if v2 { n } else { n / SCALE });
    match method.trim_end_matches("V2") {
        "name" => {
            return Ok(if id == ONT {
                b"ONT Token"
            } else {
                b"ONG Token"
            }
            .to_vec())
        }
        "symbol" => return Ok(if id == ONT { b"ONT" } else { b"ONG" }.to_vec()),
        "decimals" => return Ok(neo(if id == ONT { 0 } else { 9 } + if v2 { 9 } else { 0 })),
        "totalSupply" => {
            return Ok(report(if id == ONT {
                supply(ONT)
            } else {
                balance(s, &supply_key)?
            }))
        }
        "balanceOf" => return Ok(report(balance(s, &account(id, &read_addr(r)?))?)),
        "allowance" => {
            return Ok(neo(allowance_amount(
                s,
                id,
                &read_addr(r)?,
                &read_addr(r)?,
                v2,
            )?))
        }
        "totalAllowance" => {
            let prefix = account(id, &read_addr(r)?);
            let mut total = 0u128;
            for (k, raw) in s
                .range(prefix.clone()..)
                .take_while(|(k, _)| k.starts_with(&prefix))
            {
                if k != &prefix {
                    total = total
                        .checked_add(decode_balance(raw)?)
                        .ok_or("allowance total overflow")?;
                }
            }
            return Ok(report(total));
        }
        "init" => {
            if balance(s, &supply_key)? != 0 {
                return Err("token already initialized".into());
            }
            let mut distribution = BTreeMap::new();
            if id == ONG {
                distribution.insert(address(ONT), supply(ONG));
            } else {
                let mut args = Reader { rest: r.blob()? };
                let mut total = 0u128;
                for _ in 0..number(&mut args)? {
                    let a = read_addr(&mut args)?;
                    let n = u128::from(number(&mut args)?) * SCALE;
                    total += n;
                    if total > supply(ONT) {
                        return Err("invalid ONT distribution".into());
                    }
                    *distribution.entry(a).or_insert(0) += n;
                }
                if total != supply(ONT) {
                    return Err("invalid ONT distribution".into());
                }
            }
            for (a, n) in distribution {
                put(s, account(id, &a), n)?;
                notify(c, id, &[0; 20], &a, n)?;
            }
            put(s, supply_key, supply(id))?;
        }
        "approve" => {
            let from = read_addr(r)?;
            let to = read_addr(r)?;
            let n = amount(r, id, v2, false)?;
            c.require(&from)?;
            put(s, allowance(id, &from, &to), n)?;
        }
        "transfer" => {
            let wrap = id == ONT && !v2 && c.height <= c.network.last_wrapping;
            let mut transfers = Vec::new();
            for _ in 0..number(r)? {
                transfers.push((read_addr(r)?, read_addr(r)?, amount(r, id, v2, wrap)?));
            }
            for (from, to, n) in transfers {
                if n > 0 {
                    c.require(&from)?;
                    transfer(s, c, id, &from, &to, n)?;
                }
            }
        }
        "transferFrom" => {
            let sender = read_addr(r)?;
            let from = read_addr(r)?;
            let to = read_addr(r)?;
            let n = amount(r, id, v2, false)?;
            if n == 0 {
                return Ok(vec![0]);
            }
            if !(c.time > c.network.holder_deadline
                && c.witness(&address(ONT))
                && sender == to
                && from == address(ONT))
            {
                c.require(&sender)?;
            }
            debit(s, allowance(id, &from, &sender), n)?;
            transfer(s, c, id, &from, &to, n)?;
        }
        "unboundOngToGovernance" => unbind(s, c, None)?,
        "burnOng" => {
            if balance(s, &supply_key)? != supply(ONG) {
                return Err("ONG supply already changed".into());
            }
            let n = supply(ONG) / 5;
            put(s, supply_key, supply(ONG) - n)?;
            let k = account(ONG, &address(ONT));
            let left = balance(s, &k)?
                .checked_sub(n)
                .ok_or("insufficient burn reserve")?;
            put(s, k, left)?;
            notify(c, ONG, &address(ONT), &[0; 20], n)?;
        }
        _ => return Err("unknown token method".into()),
    }
    Ok(vec![1])
}

pub(super) fn invoke(
    s: &mut Storage,
    c: &mut Context,
    id: u8,
    method: &str,
    r: &mut Reader,
) -> NodeResult<Vec<u8>> {
    run(
        &mut TokenCache {
            state: s,
            touched: None,
        },
        c,
        id,
        method,
        r,
    )
}

pub(super) fn transfer_keys(id: u8, method: &str, args: &[u8]) -> NodeResult<BTreeSet<Vec<u8>>> {
    let mut r = Reader { rest: args };
    let mut keys = BTreeSet::new();
    let n = if method == "transfer" {
        number(&mut r)?
    } else {
        1
    };
    for _ in 0..n {
        let sender = if method == "transferFrom" {
            Some(read_addr(&mut r)?)
        } else {
            None
        };
        let from = read_addr(&mut r)?;
        let to = read_addr(&mut r)?;
        if let Some(sender) = sender {
            keys.insert(allowance(id, &from, &sender));
        }
        r.blob()?;
        for a in [from, to] {
            keys.insert(account(id, &a));
            if id == ONT {
                keys.insert(key(ONT, &[b"unboundTimeOffset", &a]));
                keys.insert(allowance(ONG, &address(ONT), &a));
                keys.insert(account(ONG, &address(ONT)));
                keys.insert(account(ONG, &a));
            }
        }
    }
    if !r.rest.is_empty() {
        return Err("trailing transfer args".into());
    }
    Ok(keys)
}

pub(super) fn transfer_changes(
    mut state: Storage,
    c: &mut Context,
    id: u8,
    method: &str,
    args: &[u8],
) -> NodeResult<Storage> {
    let mut keys = BTreeSet::new();
    run(
        &mut TokenCache {
            state: &mut state,
            touched: Some(&mut keys),
        },
        c,
        id,
        method,
        &mut Reader { rest: args },
    )?;
    // Empty raw values are Go's deletion markers. A serialized StorageItem is nonempty.
    Ok(keys
        .into_iter()
        .map(|k| {
            let raw = state.remove(&k).unwrap_or_default();
            (k, raw)
        })
        .collect())
}

pub(super) fn normalize_ong(s: &mut Storage, addr: &Address) -> NodeResult<()> {
    let k = account(ONG, addr);
    let n = balance(s, &k)?;
    if n == 0 {
        s.remove(&k);
    } else {
        put(
            &mut TokenCache {
                state: s,
                touched: None,
            },
            k,
            n,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grant_uses_the_accounts_offset_and_whole_ont_until_the_network_cutoff() {
        let owner = [3; 20];
        let cutoff = crate::network().holder_deadline;
        let start = cutoff - GENESIS - 2;
        let mut storage = Storage::new();
        put(
            &mut TokenCache {
                state: &mut storage,
                touched: None,
            },
            account(ONT, &owner),
            7 * SCALE + SCALE - 1,
        )
        .unwrap();
        storage.insert(
            key(ONT, &[b"unboundTimeOffset", &owner]),
            item(0, &start.to_le_bytes()),
        );
        let rate = u128::from(OLD_RATES[(start / YEAR) as usize]);
        for (timestamp, expected) in [
            (cutoff - 2, 0),
            (cutoff - 1, 7 * rate),
            (cutoff, 14 * rate),
            (cutoff + 1, 14 * rate),
        ] {
            assert_eq!(
                grant(&storage, &owner, u64::from(timestamp)).unwrap(),
                expected
            );
        }
    }
}
