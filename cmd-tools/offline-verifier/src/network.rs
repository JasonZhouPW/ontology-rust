// Network selection is immutable for the lifetime of a node, including download workers.
use serde_json::{json, Value};
use std::sync::OnceLock;

pub(crate) const NEW_WITHDRAW_BLOCK: u32 = 2_800_000;

pub struct Checkpoint {
    pub height: u32,
    pub block_hash: &'static str,
    pub block_root: &'static str,
    pub state_root: &'static str,
}

pub struct Network {
    pub name: &'static str,
    pub id: u64,
    pub chain_id: u64,
    pub genesis: &'static [u8],
    pub genesis_hash: &'static str,
    pub checkpoints: &'static [Checkpoint],
    pub(crate) governance: Option<crate::node::vbft::governance::Pool>,
    pub quorum: u32,
    pub extra_signers: u32,
    pub decimals: u32,
    pub burn: u32,
    pub last_wrapping: u32,
    pub legacy_end: u32,
    pub new_ontid: u32,
    pub destroyed: u32,
    pub ontfs: u32,
    pub holder_deadline: u32, // Absolute block timestamp (UTC).
    pub(crate) state_tree: u32,
    last_old_opcode: u32,
    last_old_gas: u32,
    deprecate_api: u32,
    self_governance: u32,
    peer_cost: u32,
    fee_split: u32,
    prague: u32,
}

pub const MAINNET: Network = Network {
    name: "mainnet",
    id: 1,
    chain_id: 58,
    genesis: crate::MAINNET_GENESIS,
    genesis_hash: crate::MAINNET_GENESIS_HASH,
    checkpoints: &[
        Checkpoint {
            height: 20942351,
            block_hash: "8380568b603d84e52bbfe7d014a4938bc43d539a8d17f5c271d517336f550c8f",
            block_root: "107736222a32ff31536059d5ab255655894edcce2a0e50b0425c2f8408089f44",
            state_root: "ee0e74fb6cfc4bee6495ec3e020aafbebc1c3d654326b77fba37ce9402f428a8",
        },
        Checkpoint {
            height: 20951014,
            block_hash: "fd3dfb093f2a6155ce272af5f08e577e50038c1ba4cee57bfed8e8fd6e73384a",
            block_root: "723206dad9e9785b2add0a844c052d766f53dc8eeb21b57edb46620cc7729215",
            state_root: "2cd7b6410e33c0ed61bf21fc57712560a6176b792535684b2636e116b1273937",
        },
    ],
    governance: None,
    quorum: 20_000_000,
    extra_signers: 20_951_000,
    decimals: 13_920_000,
    burn: 19_500_000,
    last_wrapping: 17_370_000,
    legacy_end: 20_770_894,
    new_ontid: 9_000_000,
    destroyed: 11_700_000,
    ontfs: 8_550_000,
    holder_deadline: 1_594_080_000,
    state_tree: 3_000_000,
    last_old_opcode: 6_300_000,
    last_old_gas: 8_500_000,
    deprecate_api: 8_600_000,
    self_governance: 8_600_000,
    peer_cost: 9_400_000,
    fee_split: 16_490_000,
    prague: 20_800_000,
};
pub const POLARIS: Network = Network {
    name: "polaris",
    id: 2,
    chain_id: 5851,
    genesis: include_bytes!("../node-testdata/polaris-genesis.bin"),
    genesis_hash: "e89045d0e9ba4e68502bd1b612301c8513a268a34ef0a88841e9cc26a310f3e5",
    checkpoints: &[Checkpoint {
        height: 2643676,
        block_hash: "3fed536527f658f60e39cc93720329899c7de960d6fa6169f294cda1691b1815",
        block_root: "bf028a748386aa8bca19526706e30f42e7cc4979a5a8c799690f52563dd23545",
        state_root: "c3a06f45d08079d397befdc8c1ccaec4bbdaae12761c6e5c47948e806e810b67",
    }],
    governance: None,
    quorum: 0,
    extra_signers: 2_644_300,
    decimals: 0,
    burn: 0,
    last_wrapping: 0,
    legacy_end: 2_500_000,
    new_ontid: 0,
    destroyed: 0,
    ontfs: 0,
    holder_deadline: 1_593_302_400,
    state_tree: 0,
    last_old_opcode: 0,
    last_old_gas: 0,
    deprecate_api: 0,
    self_governance: 0,
    peer_cost: 0,
    fee_split: 0,
    prague: 2_230_000,
};

// The local operator supplies a committee genesis. Its hash separates local databases
// and journals, and its wire magic cannot match the two public networks.
fn local_genesis(path: &str) -> crate::Result<Network> {
    use std::io::Read;
    let mut raw = Vec::new();
    std::fs::File::open(path)
        .map_err(|_| "cannot open local genesis")?
        .take(1_048_577)
        .read_to_end(&mut raw)
        .map_err(|_| "cannot read local genesis")?;
    if raw.len() > 1_048_576 {
        return Err("oversize local genesis");
    }
    let mut reader = crate::Reader { rest: &raw };
    let header = crate::read_header(&mut reader)?;
    if header.height != 0
        || header.parent != [0; 32]
        || header.root != [0; 32]
        || reader.rest != [0; 6]
    {
        return Err("local genesis requires an unsigned empty height-zero block");
    }
    let info =
        serde_json::from_slice(header.payload).map_err(|_| "invalid local genesis payload")?;
    let governance = crate::node::vbft::governance::Pool::from_genesis(&info)
        .map_err(|_| "invalid local governance bootstrap")?;
    let digest = header.hash;
    // Older binaries ignore local_governance in a custom genesis. Isolate their
    // ledgers so neither version can append under the other consensus rules.
    let ledger_domain = if governance.is_some() {
        crate::hash(&[b"ontology-local-fixed-stakes-v1".as_slice(), &digest].concat())
    } else {
        digest
    };
    let id = u64::from_le_bytes(ledger_domain[..8].try_into().unwrap()) | (1 << 63);
    static LOCAL: OnceLock<(Vec<u8>, String)> = OnceLock::new();
    LOCAL
        .set((raw, crate::display(digest)))
        .map_err(|_| "network already selected")?;
    let (genesis, genesis_hash) = LOCAL.get().ok_or("missing local genesis")?;
    Ok(Network {
        name: "local",
        id,
        chain_id: id,
        governance,
        genesis,
        genesis_hash,
        checkpoints: &[],
        quorum: 0,
        state_tree: u32::MAX,
        ..MAINNET
    })
}

static SELECTED: OnceLock<Network> = OnceLock::new();
pub fn network() -> &'static Network {
    SELECTED.get().unwrap_or(&MAINNET)
}
pub fn select(name: Option<&str>) -> crate::Result<()> {
    let network = match name {
        Some("mainnet") => MAINNET,
        Some("polaris") => POLARIS,
        Some(s) if s.starts_with("local:") => local_genesis(&s[6..])?,
        _ => return Err("expected --network mainnet, polaris or local:GENESIS.bin"),
    };
    SELECTED
        .set(network)
        .map_err(|_| "network already selected")
}

impl Network {
    // Expose protocol decisions even for VMs whose execution is still incomplete.
    pub fn rules(&self, h: u32, time: u32) -> Value {
        let checkpoint = self.checkpoints.iter().find(|c| c.height == h).map(|c| {
            json!({
                "block_hash":c.block_hash,"block_root":c.block_root,"state_merkle_root":c.state_root
            })
        });
        json!({"network":self.name,"checkpoint":checkpoint,"height":h,"timestamp":time,
          "state_hash":h>=self.state_tree,"new_neovm_opcodes":h>self.last_old_opcode,
          "gas_rounding":h>self.last_old_gas,"deprecated_contract_api":h>=self.deprecate_api,
          "self_governance":h>=self.self_governance,"ontfs_available":h>=self.ontfs && h<self.legacy_end,
          "new_ontid":h>=self.new_ontid,"set_peer_cost":h>=self.peer_cost,"new_peer_cost_split":h>self.peer_cost,
          "track_destroyed":h>=self.destroyed,"decimals_v2":h>=self.decimals,
          "adjusted_gas_refund_block":h==13_920_628,"fee_split_fix":h>self.fee_split,
          "strict_ont_transfer":h>self.last_wrapping,"burn_ong_method":h>=self.burn,
          "strict_quorum":h>=self.quorum,"prague":h>=self.prague,"legacy_contracts_disabled":h>=self.legacy_end,
          "extra_signers":h>=self.extra_signers,"governance_v2":h>=414_100,"new_withdraw":h>NEW_WITHDRAW_BLOCK,
          "cross_chain_new_proof":h>0,"after_holder_deadline":time>self.holder_deadline})
    }
}
