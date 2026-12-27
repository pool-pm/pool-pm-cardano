use pallas::crypto::hash::Hasher;
use pallas::ledger::primitives::{conway, Metadatum, StakeCredential};
use pallas::ledger::traverse::{
    Era, MultiEraBlock, MultiEraCertKind, MultiEraInput, MultiEraOutput, MultiEraTx,
};

use crate::event::{CatalystInfo, MetadataEntry};

/// CIP-36/CIP-15 Catalyst voting registration and its separate witness label.
/// Surfaced as a structured `CatalystInfo` (see `extract_catalyst`), not a text line.
const CATALYST_REGISTRATION: u64 = 61284;
const CATALYST_WITNESS: u64 = 61285;

/// A tx's metadata, label by label, as data rather than as rendered text.
///
/// The values travel intact so the client decides what any of it means — a metadata
/// schema then costs a frontend deploy, not a server restart, the same reasoning that
/// sends datums raw. Flattening here used to discard everything but the shape: label 1
/// carries `{"timestamp": …, "absolute_slot": …}` on ~9,800 txs a month and the server
/// sent the two key names, having thrown the values away.
///
/// Catalyst's two labels are omitted: they're surfaced structurally as `CatalystInfo`,
/// and a second raw copy would only be rendered twice.
pub fn extract_tx_metadata(tx: &MultiEraTx<'_>) -> Option<Vec<MetadataEntry>> {
    let metadata = tx.metadata();
    let mut entries: Vec<(u64, &Metadatum)> = metadata.collect();
    if entries.is_empty() {
        return None;
    }
    entries.sort_by_key(|(label, _)| *label);
    let out: Vec<MetadataEntry> = entries
        .into_iter()
        .filter(|(label, _)| !matches!(*label, CATALYST_REGISTRATION | CATALYST_WITNESS))
        .map(|(label, datum)| MetadataEntry {
            label,
            value: metadatum_to_json(datum),
        })
        .collect();
    (!out.is_empty()).then_some(out)
}

/// A `Metadatum` as JSON, shaped so nothing is lost and nothing is guessed.
///
/// Text and integers map to their JSON counterparts. Bytes become `{"bytes": "…"}` and
/// maps `{"map": [{"k": …, "v": …}]}` — tagged rather than flattened, because metadata
/// keys aren't always text and a byte string isn't distinguishable from a string once
/// it's been rendered as one. Integers keep JSON numbers: metadata integers are bounded
/// by the ledger to 64 bits, and every one seen in practice is a count or a timestamp.
fn metadatum_to_json(datum: &Metadatum) -> serde_json::Value {
    use serde_json::{json, Value};
    match datum {
        Metadatum::Int(i) => json!(i128::from(*i)),
        Metadatum::Bytes(b) => json!({ "bytes": hex::encode(b.as_slice()) }),
        Metadatum::Text(t) => Value::String(t.clone()),
        Metadatum::Array(items) => Value::Array(items.iter().map(metadatum_to_json).collect()),
        Metadatum::Map(entries) => json!({
            "map": entries
                .iter()
                .map(|(k, v)| json!({ "k": metadatum_to_json(k), "v": metadatum_to_json(v) }))
                .collect::<Vec<_>>()
        }),
    }
}

/// The output's datum as hex, for script addresses only.
///
/// Gated on the address being a script because that's where protocol datums live, and
/// sending every datum on the chain would be paying for data no reader can use. Measured
/// over 200 blocks, script datums are ~360 bytes a block raw — around 1% of the feed.
///
/// An output can carry its datum inline or reference it by hash, and which a protocol
/// picks decides whether its orders are readable at all: WingRiders publishes 955 orders
/// by hash for every 1 inline. But the datum is nearly always in the same transaction's
/// witness set regardless — 155 of 156 sampled — so a hash is resolved there rather than
/// given up on.
pub fn datum_hex(
    tx: &MultiEraTx<'_>,
    output: &pallas::ledger::traverse::MultiEraOutput<'_>,
    address: &str,
) -> Option<String> {
    use pallas::ledger::primitives::conway::DatumOption;
    if !address.starts_with("addr1w") && !address.starts_with("addr1z") {
        return None;
    }
    match output.datum()? {
        // `KeepRaw` hands back the bytes as they appeared on chain, so nothing is
        // re-encoded and the client sees exactly what the protocol wrote.
        DatumOption::Data(data) => Some(hex::encode(data.0.raw_cbor())),
        DatumOption::Hash(hash) => tx
            .plutus_data()
            .iter()
            .find(|data| Hasher::<256>::hash(data.raw_cbor()) == hash)
            .map(|data| hex::encode(data.raw_cbor())),
    }
}

/// Extract a CIP-36/CIP-15 Catalyst voting registration (label 61284). The
/// registrant's stake address is `blake2b-224(staking vkey)` (field `2`) built into
/// a reward address. `live_stake` is left `None` (filled by the stake-feed walk).
pub fn extract_catalyst(tx: &MultiEraTx<'_>, mainnet: bool) -> Option<CatalystInfo> {
    let metadata = tx.metadata();
    let Metadatum::Map(entries) = metadata.find(CATALYST_REGISTRATION)? else {
        return None;
    };
    // Field 2 = the staking public key (32-byte ed25519 vkey).
    let vkey = entries.iter().find_map(|(k, v)| match (k, v) {
        (Metadatum::Int(i), Metadatum::Bytes(b)) if i128::from(*i) == 2 => Some(b),
        _ => None,
    })?;
    let cred = Hasher::<224>::hash(vkey);
    Some(CatalystInfo {
        stake_address: stake_address_from_cred_bytes(cred.as_ref(), mainnet),
        live_stake: None,
    })
}

pub type DrepDelegationChange = (Vec<u8>, Option<Vec<u8>>);

/// (operator_hash, pledge, cost, margin_numerator, margin_denominator)
pub type PoolUpdate = (Vec<u8>, u64, u64, u64, u64);

/// (full StakeCredential, Some(pool_hash)) for delegation,
/// (full StakeCredential, None) for deregistration.
pub type PoolDelegationCert = (StakeCredential, Option<Vec<u8>>);

pub fn stake_credential_bytes(cred: &StakeCredential) -> Vec<u8> {
    match cred {
        StakeCredential::AddrKeyhash(h) => h.as_ref().to_vec(),
        StakeCredential::ScriptHash(h) => h.as_ref().to_vec(),
    }
}

/// Extract the 28-byte stake credential from raw address bytes.
/// Works for base addresses (types 0-3) and reward addresses (types 14-15).
pub fn stake_credential_from_address_bytes(addr: &[u8]) -> Option<Vec<u8>> {
    if addr.is_empty() {
        return None;
    }
    let addr_type = addr[0] >> 4;
    match addr_type {
        // Base addresses: 1 header + 28 payment + 28 stake
        0..=3 if addr.len() >= 57 => Some(addr[29..57].to_vec()),
        // Reward addresses: 1 header + 28 stake
        14 | 15 if addr.len() >= 29 => Some(addr[1..29].to_vec()),
        _ => None,
    }
}

/// Extract the 28-byte stake credential of an address given as a bech32 string (base or reward
/// address), or None for enterprise/pointer/byron/unparseable addresses without a stake part.
pub fn stake_credential_from_bech32(address: &str) -> Option<Vec<u8>> {
    let bytes = pallas::ledger::addresses::Address::from_bech32(address)
        .ok()?
        .to_vec();
    stake_credential_from_address_bytes(&bytes)
}

pub fn stake_address_bech32(cred: &StakeCredential, mainnet: bool) -> String {
    use bech32::{Bech32, Hrp};
    let (header, hrp) = match (cred, mainnet) {
        (StakeCredential::AddrKeyhash(_), true) => (0xe1u8, "stake"),
        (StakeCredential::AddrKeyhash(_), false) => (0xe0u8, "stake_test"),
        (StakeCredential::ScriptHash(_), true) => (0xf1u8, "stake"),
        (StakeCredential::ScriptHash(_), false) => (0xf0u8, "stake_test"),
    };
    let hash = stake_credential_bytes(cred);
    let mut payload = Vec::with_capacity(29);
    payload.push(header);
    payload.extend_from_slice(&hash);
    bech32::encode::<Bech32>(Hrp::parse(hrp).unwrap(), &payload).unwrap()
}

/// Build a bech32 stake address from raw 28-byte credential bytes.
/// Assumes key-based credential (0xe1/0xe0 header). Used when we only
/// have the raw bytes (e.g. from drep_delegation_changes) without the
/// StakeCredential enum.
pub fn stake_address_from_cred_bytes(cred: &[u8], mainnet: bool) -> String {
    use bech32::{Bech32, Hrp};
    let (header, hrp) = if mainnet {
        (0xe1u8, "stake")
    } else {
        (0xe0u8, "stake_test")
    };
    let mut payload = Vec::with_capacity(29);
    payload.push(header);
    payload.extend_from_slice(cred);
    bech32::encode::<Bech32>(Hrp::parse(hrp).unwrap(), &payload).unwrap()
}

pub fn drep_to_bytes(drep: &conway::DRep) -> Vec<u8> {
    match drep {
        conway::DRep::Key(h) => [&[0x00], h.as_ref()].concat(),
        conway::DRep::Script(h) => [&[0x01], h.as_ref()].concat(),
        conway::DRep::Abstain => vec![0x02],
        conway::DRep::NoConfidence => vec![0x03],
    }
}

/// Extracted voting procedure: (voter, gov_action_id, vote).
pub type ExtractedVote = (conway::Voter, conway::GovActionId, conway::Vote);

/// The inputs a transaction actually spends and the outputs it actually creates, honouring
/// phase-2 validity. A valid tx (including all Byron/pre-Alonzo txs) uses its regular
/// inputs/outputs. A phase-2-invalid ("script-invalid") tx is recorded on-chain but the ledger
/// applies ONLY its collateral: it spends its collateral inputs and creates its collateral
/// return, placed at the ledger output index = the number of regular outputs (so a later spend
/// resolves against the correct UTXO ref). Its regular inputs/outputs, mints, withdrawals and
/// certificates never take effect. Returned outputs are `(index, output)` pairs.
pub fn effective_io<'a>(
    tx: &'a MultiEraTx<'_>,
) -> (Vec<MultiEraInput<'a>>, Vec<(usize, MultiEraOutput<'a>)>) {
    if tx.is_valid() {
        (tx.inputs(), tx.outputs().into_iter().enumerate().collect())
    } else {
        let idx = tx.outputs().len();
        (
            tx.collateral(),
            tx.collateral_return()
                .into_iter()
                .map(|o| (idx, o))
                .collect(),
        )
    }
}

/// Every transaction of a block, sub-transactions included, in the order the ledger applies
/// them. See [`with_sub_transactions`].
pub fn block_txs<'a>(block: &'a MultiEraBlock<'_>) -> Vec<MultiEraTx<'a>> {
    block
        .txs()
        .into_iter()
        .flat_map(with_sub_transactions)
        .collect()
}

/// A top-level transaction preceded by its Dijkstra sub-transactions, each a transaction of its
/// own: it has its own hash, inputs, outputs, certificates and votes, and later transactions
/// spend its outputs by that hash. db-sync stores one `tx` row for each, too.
///
/// The ledger applies the sub-transactions first, so when both change the same delegation the
/// top-level one wins. If the top-level transaction failed phase 2, none of its
/// sub-transactions took effect and they are left out.
pub fn with_sub_transactions(tx: MultiEraTx<'_>) -> Vec<MultiEraTx<'_>> {
    if !tx.is_valid() {
        return vec![tx];
    }
    let mut txs = tx.clone().into_sub_transactions();
    txs.push(tx);
    txs
}

/// Era tag of a Dijkstra transaction in the node's local protocols, which number the eras from
/// Byron = 0 (Conway = 6), unlike the block encoding.
const LOCAL_ERA_DIJKSTRA: u8 = 7;

/// Decode a transaction read from the node's mempool, tagged with its era. Dijkstra mempool
/// transactions carry no validity flag, so they're decoded by era instead of by trying each.
pub fn decode_mempool_tx(
    era: u8,
    cbor: &[u8],
) -> Result<MultiEraTx<'_>, pallas::ledger::traverse::Error> {
    if era == LOCAL_ERA_DIJKSTRA {
        MultiEraTx::decode_for_era(Era::Dijkstra, cbor)
            .map_err(pallas::ledger::traverse::Error::invalid_cbor)
    } else {
        MultiEraTx::decode(cbor)
    }
}

/// Lovelace a Dijkstra transaction pays straight into reward accounts, as
/// `(reward address bytes, amount)`: the reverse of a withdrawal.
pub fn direct_deposits<'a>(tx: &'a MultiEraTx<'_>) -> Vec<(&'a [u8], u64)> {
    tx.direct_deposits()
        .into_iter()
        .flatten()
        .filter(|(account, _)| account.len() >= REWARD_ADDRESS_LEN)
        .map(|(account, amount)| (account.as_slice(), *amount))
        .collect()
}

/// A reward address: 1 header byte + 28-byte stake credential.
const REWARD_ADDRESS_LEN: usize = 29;

/// Whether this block certifies a Leios endorser block. Its transactions are then the endorser
/// block's, which only the node's local chain-sync puts in the body: node-to-node block-fetch
/// serves the block without them.
pub fn certifies_endorser_block(cbor: &[u8]) -> bool {
    MultiEraBlock::decode(cbor).is_ok_and(|block| block.leios_certificate().is_some())
}

pub trait MultiEraTxExt {
    /// Pool delegation certificates with full StakeCredential preserved.
    fn pool_delegation_certs(&self) -> Vec<PoolDelegationCert>;

    fn drep_delegation_changes(&self) -> Vec<DrepDelegationChange>;

    /// Pool registration certificates (used for both new pools and parameter updates).
    fn pool_updates(&self) -> Vec<PoolUpdate>;

    /// Pool retirement certificates as `(operator, retiring_epoch)`.
    fn pool_retirements(&self) -> Vec<(Vec<u8>, u64)>;

    /// Governance votes, one entry per voter and action.
    fn votes(&self) -> Vec<ExtractedVote>;
}

impl MultiEraTxExt for MultiEraTx<'_> {
    fn pool_delegation_certs(&self) -> Vec<PoolDelegationCert> {
        self.certs()
            .iter()
            .filter_map(|cert| match cert.kind()? {
                MultiEraCertKind::StakeDelegation(cred, pool)
                | MultiEraCertKind::StakeVoteDeleg(cred, pool, _)
                | MultiEraCertKind::StakeRegDeleg(cred, pool, _)
                | MultiEraCertKind::StakeVoteRegDeleg(cred, pool, _, _) => {
                    Some((cred.clone(), Some(pool.as_ref().to_vec())))
                }
                MultiEraCertKind::StakeDeregistration(cred) | MultiEraCertKind::UnReg(cred, _) => {
                    Some((cred.clone(), None))
                }
                _ => None,
            })
            .collect()
    }

    fn drep_delegation_changes(&self) -> Vec<DrepDelegationChange> {
        self.certs()
            .iter()
            .filter_map(|cert| match cert.kind()? {
                MultiEraCertKind::VoteDeleg(cred, drep)
                | MultiEraCertKind::StakeVoteDeleg(cred, _, drep)
                | MultiEraCertKind::VoteRegDeleg(cred, drep, _)
                | MultiEraCertKind::StakeVoteRegDeleg(cred, _, drep, _) => {
                    Some((stake_credential_bytes(cred), Some(drep_to_bytes(drep))))
                }
                MultiEraCertKind::StakeDeregistration(cred) | MultiEraCertKind::UnReg(cred, _) => {
                    Some((stake_credential_bytes(cred), None))
                }
                _ => None,
            })
            .collect()
    }

    fn pool_updates(&self) -> Vec<PoolUpdate> {
        self.certs()
            .iter()
            .filter_map(|cert| match cert.kind()? {
                MultiEraCertKind::PoolRegistration(pool) => Some((
                    pool.operator.as_ref().to_vec(),
                    pool.pledge,
                    pool.cost,
                    pool.margin.numerator,
                    pool.margin.denominator,
                )),
                _ => None,
            })
            .collect()
    }

    fn pool_retirements(&self) -> Vec<(Vec<u8>, u64)> {
        self.certs()
            .iter()
            .filter_map(|cert| match cert.kind()? {
                MultiEraCertKind::PoolRetirement(operator, epoch) => {
                    Some((operator.as_ref().to_vec(), epoch))
                }
                _ => None,
            })
            .collect()
    }

    fn votes(&self) -> Vec<ExtractedVote> {
        self.voting_procedures()
            .into_iter()
            .flatten()
            .flat_map(|(voter, actions)| {
                actions.iter().map(|(action_id, procedure)| {
                    (voter.clone(), action_id.clone(), procedure.vote.clone())
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real mainnet phase-2-invalid transaction (956c5eff…): 1 regular input, 2 collateral
    /// inputs. `effective_io` must ignore its regular inputs/outputs and use only collateral.
    #[test]
    fn effective_io_uses_only_collateral_for_invalid_tx() {
        let bytes = hex::decode(include_str!("testdata/invalid_tx_956c5eff.hex").trim()).unwrap();
        let tx = MultiEraTx::decode(&bytes).unwrap();

        assert!(!tx.is_valid(), "fixture must be a phase-2-invalid tx");
        assert!(!tx.collateral().is_empty());
        // The fixture's regular inputs differ from its collateral, so the test distinguishes.
        assert_ne!(tx.inputs().len(), tx.collateral().len());

        let (inputs, outputs) = effective_io(&tx);

        // Spends the collateral inputs, not the (never-applied) regular inputs.
        assert_eq!(inputs.len(), tx.collateral().len());
        assert_eq!(inputs[0].hash(), tx.collateral()[0].hash());
        // Creates only the collateral return (0 or 1), at the ledger index = #regular outputs.
        assert_eq!(outputs.len(), tx.collateral_return().iter().count());
        if let Some((idx, _)) = outputs.first() {
            assert_eq!(*idx, tx.outputs().len());
        }
    }

    fn text(s: &str) -> Metadatum {
        Metadatum::Text(s.to_string())
    }

    /// Every `Metadatum` shape survives the trip to JSON.
    ///
    /// This is the whole of the server's remaining job with metadata: hand the values
    /// over intact so the client can decide what they mean. Anything lost here is lost
    /// for good, because there's nowhere else to recover it from.
    #[test]
    fn metadatum_shapes_survive_as_json() {
        assert_eq!(
            metadatum_to_json(&text("hello")),
            serde_json::json!("hello")
        );
        assert_eq!(
            metadatum_to_json(&Metadatum::Int(42.into())),
            serde_json::json!(42)
        );
        assert_eq!(
            metadatum_to_json(&Metadatum::Int((-7).into())),
            serde_json::json!(-7)
        );
        // Tagged, not rendered as a string: a byte string and a string are different
        // things, and flattening makes them indistinguishable.
        assert_eq!(
            metadatum_to_json(&Metadatum::Bytes(vec![0xde, 0xad].into())),
            serde_json::json!({ "bytes": "dead" })
        );
        assert_eq!(
            metadatum_to_json(&Metadatum::Array(vec![text("a"), Metadatum::Int(1.into())])),
            serde_json::json!(["a", 1])
        );
    }

    /// Metadata keys aren't always text, which is why a map keeps its `k`/`v` pairs
    /// rather than collapsing into a JSON object.
    #[test]
    fn a_map_keeps_keys_that_are_not_text() {
        let datum = Metadatum::Map(
            vec![
                (text("timestamp"), Metadatum::Int(1785570471.into())),
                (Metadatum::Int(0.into()), text("by-number")),
            ]
            .into(),
        );
        assert_eq!(
            metadatum_to_json(&datum),
            serde_json::json!({ "map": [
                { "k": "timestamp", "v": 1785570471 },
                { "k": 0, "v": "by-number" }
            ]})
        );
    }

    #[test]
    fn stake_credential_extraction_by_address_type() {
        let cred = vec![0x42u8; 28];
        // Base address (type 0): 1 header + 28 payment + 28 stake.
        let base = [&[0x01u8][..], &[0x11; 28], &cred].concat();
        assert_eq!(
            stake_credential_from_address_bytes(&base),
            Some(cred.clone())
        );
        // Reward address (type 14, header 0xe1): 1 header + 28 stake.
        let reward = [&[0xe1u8][..], &cred].concat();
        assert_eq!(
            stake_credential_from_address_bytes(&reward),
            Some(cred.clone())
        );
        // Enterprise address (type 6, header 0x61): no stake part.
        let enterprise = [&[0x61u8][..], &[0x11; 28]].concat();
        assert_eq!(stake_credential_from_address_bytes(&enterprise), None);
        // Empty / too short.
        assert_eq!(stake_credential_from_address_bytes(&[]), None);
        assert_eq!(stake_credential_from_address_bytes(&[0x01, 0x02]), None);
    }

    #[test]
    fn stake_address_from_cred_bytes_roundtrips() {
        let cred = vec![0x42u8; 28];

        let mainnet = stake_address_from_cred_bytes(&cred, true);
        assert!(mainnet.starts_with("stake1"));
        let (hrp, data) = bech32::decode(&mainnet).unwrap();
        assert_eq!(hrp.as_str(), "stake");
        assert_eq!(data[0], 0xe1); // key-cred mainnet reward-address header
        assert_eq!(&data[1..], cred.as_slice());

        let testnet = stake_address_from_cred_bytes(&cred, false);
        assert!(testnet.starts_with("stake_test"));
        let (_, data) = bech32::decode(&testnet).unwrap();
        assert_eq!(data[0], 0xe0);
        assert_eq!(&data[1..], cred.as_slice());
    }

    fn fixture(hex_cbor: &str) -> Vec<u8> {
        hex::decode(hex_cbor.trim()).unwrap()
    }

    /// The same transaction in the block's four-element form, with its validity flag.
    fn with_validity(mempool_cbor: &[u8], valid: bool) -> Vec<u8> {
        const ARRAY_OF_3: u8 = 0x83;
        const ARRAY_OF_4: u8 = 0x84;
        assert_eq!(mempool_cbor[0], ARRAY_OF_3);
        let flag = if valid { 0xf5 } else { 0xf4 };
        [&[ARRAY_OF_4], &mempool_cbor[1..], &[flag]].concat()
    }

    /// A real Dijkstra batch, as the mempool sends it: its sub-transactions come out as
    /// transactions of their own, before the one that carries them.
    #[test]
    fn sub_transactions_come_before_their_top_level_tx() {
        let cbor = fixture(include_str!("testdata/dijkstra-sub-batch.tx"));
        let tx = decode_mempool_tx(LOCAL_ERA_DIJKSTRA, &cbor).unwrap();
        let hashes: Vec<String> = with_sub_transactions(tx)
            .iter()
            .map(|tx| tx.hash().to_string())
            .collect();
        assert_eq!(
            hashes,
            [
                "daa4f9bc268e895400c2f4edcef8e137efcf283062ff538412077613865758de",
                "94016a2d8436ce4c43fea0f58ddf225343ce56b0f06531ef2d0b8b06d7585477",
                "1701ab1f1abac7f789cb8f9bda8d7d554393edbc597c3811a9129894d89f1643",
                "d51fcf49a2cd80e49aa71db047b8d6d80a252bfc2bc196d941ec4eedfeaeecbd",
                "cb5757e09fe4e9fb349556c68db30abc24056a95b4ac4ac972b2c950822897b0",
                "984e5de3a64b4ccfa6fc720efdc1a2c496ef0a8b593cf3bf23df4a395755a82c",
            ]
        );
    }

    /// Only the collateral of a phase-2-invalid batch moves, so its sub-transactions are out.
    #[test]
    fn sub_transactions_of_an_invalid_tx_are_left_out() {
        let mempool = fixture(include_str!("testdata/dijkstra-sub-batch.tx"));
        for (valid, count) in [(true, 6), (false, 1)] {
            let cbor = with_validity(&mempool, valid);
            let tx = MultiEraTx::decode(&cbor).unwrap();
            assert_eq!(tx.is_valid(), valid);
            assert_eq!(with_sub_transactions(tx).len(), count);
        }
    }

    /// Certificates of real Dijkstra blocks are read, not skipped as an unknown era's.
    #[test]
    fn dijkstra_certificates_are_extracted() {
        let cbor = fixture(include_str!("testdata/dijkstra6.block"));
        let block = MultiEraBlock::decode(&cbor).unwrap();
        let txs = block_txs(&block);
        assert_eq!(txs.len(), 4);
        // Two pool registrations and one delegation; the other two register stake keys.
        let updates: usize = txs.iter().map(|tx| tx.pool_updates().len()).sum();
        let delegations: usize = txs.iter().map(|tx| tx.pool_delegation_certs().len()).sum();
        let certs: usize = txs.iter().map(|tx| tx.certs().len()).sum();
        assert_eq!((updates, delegations, certs), (2, 1, 5));

        let cbor = fixture(include_str!("testdata/dijkstra13.block"));
        let block = MultiEraBlock::decode(&cbor).unwrap();
        let changes: Vec<_> = block_txs(&block)
            .iter()
            .flat_map(|tx| tx.drep_delegation_changes())
            .collect();
        assert_eq!(changes.len(), 1);
        assert!(changes[0].1.is_some());
    }

    /// A certifying block as the node's local chain-sync sent it: the endorser block's
    /// transactions are in the body, and the block is recognized as one to read from there.
    #[test]
    fn a_certifying_block_is_recognized() {
        let cbor = fixture(include_str!("testdata/dijkstra-rc-2026w45-23123.block"));
        assert!(certifies_endorser_block(&cbor));
        let block = MultiEraBlock::decode(&cbor).unwrap();
        assert!(!block_txs(&block).is_empty());

        let ordinary = fixture(include_str!("testdata/dijkstra6.block"));
        assert!(!certifies_endorser_block(&ordinary));
    }

    #[test]
    fn direct_deposits_are_read() {
        // {0: inputs, 1: [], 2: fee, 25: {reward address: 7}}, no witnesses, no metadata.
        let account = [&[0xe0u8][..], &[0x42; 28]].concat();
        let cbor = hex::decode(format!(
            "83a400d9010281825820{}000180021903e81819a1581d{}07a0f6",
            "11".repeat(32),
            hex::encode(&account),
        ))
        .unwrap();
        let tx = decode_mempool_tx(LOCAL_ERA_DIJKSTRA, &cbor).unwrap();
        assert_eq!(direct_deposits(&tx), [(account.as_slice(), 7)]);
    }
}
