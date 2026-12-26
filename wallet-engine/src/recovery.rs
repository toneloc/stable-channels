//! The keys that the wallet's money goes to when the other side closes a channel alone, made from the recovery words only.

use crate::node::{Outpoint, SweepTx};
use ldk_node::bitcoin::absolute::LockTime;
use ldk_node::bitcoin::bip32::{ChildNumber, Xpriv};
use ldk_node::bitcoin::consensus::encode::serialize_hex;
use ldk_node::bitcoin::ecdsa::Signature;
use ldk_node::bitcoin::opcodes::all::{OP_CHECKSIGVERIFY, OP_CSV};
use ldk_node::bitcoin::script::Builder;
use ldk_node::bitcoin::secp256k1::{Message, Secp256k1, SecretKey};
use ldk_node::bitcoin::sighash::{EcdsaSighashType, SighashCache};
use ldk_node::bitcoin::transaction::Version;
use ldk_node::bitcoin::{
    Address, Amount, Network, OutPoint, ScriptBuf, Sequence, Transaction, TxIn, TxOut, Witness,
};
use std::collections::HashMap;

/// The node pays to one of so many keys.
const KEYS: u32 = 1000;
/// Longest signature with its type byte.
const SIGNATURE_BYTES: usize = 73;

pub struct RecoveryKeys {
    keys: Vec<SecretKey>,
    /// Index by the output's script in hex.
    scripts: HashMap<String, u16>,
}

impl RecoveryKeys {
    /// `seed` is the 64-byte seed of the recovery words. None never happens for a real seed.
    pub fn new(seed: &[u8; 64]) -> Option<Self> {
        // Only the keys are used, and they are the same on every network.
        let master = |seed: &[u8]| Xpriv::new_master(Network::Bitcoin, seed).ok();
        let node_seed = master(seed)?.private_key.secret_bytes();
        let secp = Secp256k1::new();
        let hardened = |index| ChildNumber::from_hardened_idx(index).ok();
        let base = master(&node_seed)?.derive_priv(&secp, &hardened(8)?).ok()?;
        let mut all = Self {
            keys: Vec::new(),
            scripts: HashMap::new(),
        };
        for index in 0..KEYS {
            let key = base.derive_priv(&secp, &hardened(index)?).ok()?.private_key;
            let script = witness_script(&key).to_p2wsh();
            all.scripts.insert(script.to_hex_string(), index as u16);
            all.keys.push(key);
        }
        Some(all)
    }

    pub fn find(&self, script_hex: &str) -> Option<u16> {
        self.scripts.get(script_hex).copied()
    }
}

/// The id a node made from this seed has. `seed` is the 64-byte seed of the recovery words.
pub fn node_id(seed: &[u8; 64]) -> Option<String> {
    let secp = Secp256k1::new();
    let node_seed = Xpriv::new_master(Network::Bitcoin, seed).ok()?.private_key;
    let master = Xpriv::new_master(Network::Bitcoin, &node_seed.secret_bytes()).ok()?;
    let secret = [ChildNumber::from_hardened_idx(0).ok()?];
    let key = master.derive_priv(&secp, &secret).ok()?.private_key;
    Some(key.public_key(&secp).to_string())
}

/// `<key> OP_CHECKSIGVERIFY 1 OP_CSV`: spendable one block after the close.
fn witness_script(key: &SecretKey) -> ScriptBuf {
    Builder::new()
        .push_slice(key.public_key(&Secp256k1::new()).serialize())
        .push_opcode(OP_CHECKSIGVERIFY)
        .push_int(1)
        .push_opcode(OP_CSV)
        .into_script()
}

/// Brings one such output to the wallet. The fee is at most a tenth of it, or the lowest there is.
/// None when the money is not worth its fee.
pub fn sweep(
    keys: &RecoveryKeys,
    index: u16,
    from: &Outpoint,
    sats: u64,
    to: &Address,
    rate: f64,
) -> Option<SweepTx> {
    let key = keys.keys.get(usize::from(index))?;
    let script = witness_script(key);
    let mut tx = Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint {
                txid: from.txid.parse().ok()?,
                vout: from.vout,
            },
            script_sig: ScriptBuf::new(),
            sequence: Sequence::from_consensus(1),
            witness: Witness::from_slice(&[vec![0; SIGNATURE_BYTES], script.to_bytes()]),
        }],
        output: vec![TxOut {
            value: Amount::from_sat(sats),
            script_pubkey: to.script_pubkey(),
        }],
    };
    let vbytes = tx.vsize() as u64;
    let wanted = (vbytes as f64 * rate).ceil() as u64;
    let fee = if wanted > sats / 10 { vbytes } else { wanted };
    let left = sats.checked_sub(fee)?;
    if left < to.script_pubkey().minimal_non_dust().to_sat() {
        return None;
    }
    tx.output[0].value = Amount::from_sat(left);
    let sighash = SighashCache::new(&tx)
        .p2wsh_signature_hash(0, &script, Amount::from_sat(sats), EcdsaSighashType::All)
        .ok()?;
    let signature = Secp256k1::new().sign_ecdsa(&Message::from(sighash), key);
    let signature = Signature::sighash_all(signature);
    tx.input[0].witness = Witness::from_slice(&[signature.to_vec(), script.to_bytes()]);
    Some(SweepTx {
        txid: tx.compute_txid().to_string(),
        hex: serialize_hex(&tx),
        sats: left,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ldk_node::bip39::Mnemonic;
    use ldk_node::bitcoin::consensus::encode::deserialize_hex;
    use ldk_node::lightning::sign::KeysManager;
    use std::str::FromStr;

    const WORDS: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
    const ADDRESS: &str = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq";

    fn seed() -> [u8; 64] {
        Mnemonic::from_str(WORDS).unwrap().to_seed("")
    }

    fn address() -> Address {
        Address::from_str(ADDRESS).unwrap().assume_checked()
    }

    fn close() -> Outpoint {
        Outpoint {
            txid: "c1".repeat(32),
            vout: 3,
        }
    }

    #[test]
    fn the_node_id_is_the_one_the_node_will_have() {
        use ldk_node::bitcoin::bip32::Xpriv;
        use ldk_node::lightning::sign::{KeysManager, NodeSigner, Recipient};
        let words = "legal winner thank year wave sausage worth useful legal winner thank yellow";
        let seed = Mnemonic::parse(words).unwrap().to_seed("");
        let node_seed = Xpriv::new_master(Network::Bitcoin, &seed).unwrap();
        let keys = KeysManager::new(&node_seed.private_key.secret_bytes(), 0, 0, true);
        let expected = keys.get_node_id(Recipient::Node).unwrap().to_string();
        assert_eq!(node_id(&seed), Some(expected));
    }

    #[test]
    fn the_keys_are_the_ones_the_node_uses() {
        let keys = RecoveryKeys::new(&seed()).unwrap();
        // The way the node makes its keys from the same words.
        let master = Xpriv::new_master(Network::Bitcoin, &seed()).unwrap();
        let node = KeysManager::new(&master.private_key.secret_bytes(), 1, 2, true);
        let scripts = node.possible_v2_counterparty_closed_balance_spks(&Secp256k1::new());
        assert_eq!(scripts.len(), 2 * KEYS as usize);
        // Every second one is for channels without anchors, which this wallet never has.
        for (index, script) in scripts.iter().skip(1).step_by(2).enumerate() {
            assert_eq!(keys.find(&script.to_hex_string()), Some(index as u16));
        }
        assert_eq!(keys.find("0020ff"), None);
    }

    #[test]
    fn a_sweep_pays_the_wallet_and_waits_one_block() {
        let keys = RecoveryKeys::new(&seed()).unwrap();
        let swept = sweep(&keys, 7, &close(), 200_000, &address(), 2.0).unwrap();
        let tx: Transaction = deserialize_hex(&swept.hex).unwrap();
        assert_eq!(tx.compute_txid().to_string(), swept.txid);
        assert_eq!(tx.input[0].sequence, Sequence::from_consensus(1));
        assert_eq!(tx.version, Version::TWO);
        assert_eq!(tx.output[0].script_pubkey, address().script_pubkey());
        assert_eq!(tx.output[0].value.to_sat(), swept.sats);
        let fee = 200_000 - swept.sats;
        let size = tx.vsize() as u64;
        assert!((2 * size..=2 * size + 4).contains(&fee), "{fee} for {size}");
        // The signature is by the key that the script names.
        let script = ScriptBuf::from_bytes(tx.input[0].witness.nth(1).unwrap().to_vec());
        assert_eq!(keys.find(&script.to_p2wsh().to_hex_string()), Some(7));
        let sighash = SighashCache::new(&tx)
            .p2wsh_signature_hash(0, &script, Amount::from_sat(200_000), EcdsaSighashType::All)
            .unwrap();
        let signature = Signature::from_slice(tx.input[0].witness.nth(0).unwrap()).unwrap();
        let secp = Secp256k1::new();
        let key = keys.keys[7].public_key(&secp);
        secp.verify_ecdsa(&Message::from(sighash), &signature.signature, &key)
            .unwrap();
    }

    #[test]
    fn dust_is_left_where_it_is() {
        let keys = RecoveryKeys::new(&seed()).unwrap();
        let sats = |sats, rate| sweep(&keys, 0, &close(), sats, &address(), rate).map(|tx| tx.sats);
        // A high rate would eat it up, so it waits for a block at the lowest one.
        let cheap = sats(5_000, 50.0).unwrap();
        assert!((4_850..4_900).contains(&cheap), "{cheap}");
        assert_eq!(sats(400, 1.0), None);
        assert_eq!(sats(0, 1.0), None);
    }
}
