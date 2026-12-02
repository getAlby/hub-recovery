//! Seed-only recovery of static `to_remote` scripts, not a channel monitor or a BIP84 wallet.
use anyhow::{anyhow, ensure, Context, Result};
use bip39::Mnemonic;
use bitcoin::{
    absolute,
    bip32::{ChildNumber, Xpriv},
    blockdata::constants::genesis_block,
    consensus, ecdsa,
    hashes::Hash,
    secp256k1::{All, Message, Secp256k1, SecretKey},
    sighash::SighashCache,
    transaction, Address, Amount, BlockHash, CompressedPublicKey, EcdsaSighashType, Network,
    OutPoint, ScriptBuf, Sequence, Transaction, TxIn, TxOut, Txid, Witness,
};
use ldk_node::lightning::{
    ln::chan_utils::get_to_countersigner_keyed_anchor_redeemscript, sign::STATIC_PAYMENT_KEY_COUNT,
};
use reqwest::{Client, RequestBuilder};
use serde::{de::DeserializeOwned, Deserialize};
use std::{collections::HashSet, str::FromStr, time::Duration};
use url::Url;
use zeroize::Zeroizing;

#[derive(Debug)]
pub struct StaleInput(OutPoint);
impl std::fmt::Display for StaleInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} is no longer confirmed or was spent; rescan", self.0)
    }
}

pub fn validate_endpoint(url: &Url) -> Result<()> {
    let local = match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(n)) => n == "localhost",
        None => false,
    };
    ensure!(
        url.scheme() == "https" || (local && url.scheme() == "http"),
        "use HTTPS or a loopback HTTP Esplora endpoint"
    );
    ensure!(
        url.query().is_none()
            && url.fragment().is_none()
            && url.username().is_empty()
            && url.password().is_none(),
        "use an Esplora base URL without credentials, query, or fragment"
    );
    Ok(())
}

struct Backend {
    runtime: tokio::runtime::Runtime,
    client: Client,
    base: String,
}
impl Backend {
    fn new(url: &Url) -> Result<Self> {
        validate_endpoint(url)?;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self {
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?,
            client,
            base: url.as_str().trim_end_matches('/').into(),
        })
    }
    fn get(&self, path: &str) -> RequestBuilder {
        self.client.get(format!("{}{}", self.base, path))
    }
    fn bytes(&self, request: RequestBuilder, limit: usize) -> Result<Vec<u8>> {
        // Async reqwest retains its total request deadline while streaming the body.
        self.runtime.block_on(async {
            let mut response = request
                .send()
                .await
                .map_err(|e| e.without_url())
                .context("Esplora request failed")?;
            ensure!(
                response.status().is_success(),
                "Esplora returned HTTP {}",
                response.status()
            );
            let mut bytes = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|e| e.without_url())
                .context("reading Esplora response")?
            {
                ensure!(
                    chunk.len() <= limit - bytes.len(),
                    "oversized Esplora response"
                );
                bytes.extend_from_slice(&chunk);
            }
            Ok(bytes)
        })
    }
    fn json<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        Ok(serde_json::from_slice(
            &self.bytes(self.get(path), 4_000_000)?,
        )?)
    }
    fn chain(&self, network: Network) -> Result<()> {
        let bytes = self.bytes(self.get("/block-height/0"), 128)?;
        ensure!(
            BlockHash::from_str(std::str::from_utf8(&bytes)?.trim())?
                == genesis_block(network).block_hash(),
            "Esplora genesis does not match selected network"
        );
        Ok(())
    }
    fn confirmed_unspent(&self, outpoint: OutPoint) -> Result<()> {
        #[derive(Deserialize)]
        struct Spend {
            spent: bool,
        }
        let status: Status = self.json(&format!("/tx/{}/status", outpoint.txid))?;
        if !status.confirmed {
            return Err(anyhow::Error::msg(StaleInput(outpoint)));
        }
        let spend: Spend =
            self.json(&format!("/tx/{}/outspend/{}", outpoint.txid, outpoint.vout))?;
        if spend.spent {
            return Err(anyhow::Error::msg(StaleInput(outpoint)));
        }
        Ok(())
    }
}
#[derive(Deserialize)]
struct Status {
    confirmed: bool,
}
#[derive(Deserialize)]
struct Utxo {
    txid: Txid,
    vout: u32,
    value: u64,
    status: Status,
}

struct Key {
    secret: SecretKey,
    public: CompressedPublicKey,
    redeem: ScriptBuf,
}
impl Drop for Key {
    fn drop(&mut self) {
        self.secret.non_secure_erase();
    }
}
// ldk-node 94d588b builder.rs takes the BIP32 master secret (not chain code or first
// half of the 64-byte mnemonic seed). lightning 0.2.7 KeysManager instantiates a SECOND
// master from those bytes, then uses m/8'/i'. Network version bytes don't change keys.
fn branch(mnemonic: &Mnemonic, network: Network, secp: &Secp256k1<All>) -> Result<Xpriv> {
    let seed = Zeroizing::new(mnemonic.to_seed(""));
    let mut hub = Xpriv::new_master(network, seed.as_ref())?;
    let bytes = Zeroizing::new(hub.private_key.secret_bytes());
    hub.private_key.non_secure_erase();
    let mut ldk = Xpriv::new_master(Network::Testnet, bytes.as_ref())?;
    let result = ldk.derive_priv(secp, &[ChildNumber::from_hardened_idx(8)?]);
    ldk.private_key.non_secure_erase();
    Ok(result?)
}
impl Key {
    fn new(branch: &Xpriv, index: u32, secp: &Secp256k1<All>) -> Result<Self> {
        let secret = branch
            .derive_priv(secp, &[ChildNumber::from_hardened_idx(index)?])?
            .private_key;
        let public = CompressedPublicKey(secret.public_key(secp));
        let redeem = get_to_countersigner_keyed_anchor_redeemscript(&public.0);
        Ok(Self {
            secret,
            public,
            redeem,
        })
    }
    fn scripts(&self) -> [ScriptBuf; 2] {
        [
            ScriptBuf::new_p2wpkh(&self.public.wpubkey_hash()),
            self.redeem.to_p2wsh(),
        ]
    }
}

pub struct Found {
    pub outpoint: OutPoint,
    pub value_sat: u64,
    pub index: u32,
    pub kind: &'static str,
    pub confirmed: bool,
    key: Key,
    anchor: bool,
}
pub struct Scan {
    backend: Backend,
    network: Network,
    found: Vec<Found>,
}
pub struct Plan {
    pub tx: Transaction,
    pub fee_sat: u64,
}

fn verify_prevout(tx: &Transaction, utxo: &Utxo, script: &ScriptBuf) -> Result<()> {
    ensure!(
        tx.compute_txid() == utxo.txid,
        "Esplora returned wrong funding transaction"
    );
    let out = tx
        .output
        .get(utxo.vout as usize)
        .context("funding output index out of bounds")?;
    ensure!(
        &out.script_pubkey == script
            && out.value.to_sat() == utxo.value
            && out.value <= Amount::MAX_MONEY,
        "funding output script or amount mismatch"
    );
    Ok(())
}
pub fn discover(
    mnemonic: &Mnemonic,
    network: Network,
    esplora: &Url,
    start: u32,
    count: u32,
    check_stop: impl Fn() -> Result<()>,
) -> Result<Scan> {
    let end = start.checked_add(count).context("invalid scan range")?;
    ensure!(
        count > 0 && end <= u32::from(STATIC_PAYMENT_KEY_COUNT),
        "range exceeds pinned LDK v2 keyspace"
    );
    let backend = Backend::new(esplora)?;
    check_stop()?;
    backend.chain(network)?;
    let secp = Secp256k1::new();
    let mut branch = branch(mnemonic, network, &secp)?;
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    for index in start..end {
        let key = Key::new(&branch, index, &secp)?;
        for (n, script) in key.scripts().into_iter().enumerate() {
            let address = Address::from_script(&script, network)?;
            check_stop()?;
            let utxos: Vec<Utxo> = backend.json(&format!("/address/{address}/utxo"))?;
            for utxo in utxos {
                let outpoint = OutPoint::new(utxo.txid, utxo.vout);
                ensure!(seen.insert(outpoint), "duplicate Esplora outpoint");
                ensure!(
                    seen.len() <= 10_000,
                    "too many matching outputs to safely process"
                );
                check_stop()?;
                let raw =
                    backend.bytes(backend.get(&format!("/tx/{}/raw", utxo.txid)), 4_000_000)?;
                let funding: Transaction = consensus::deserialize(&raw)?;
                verify_prevout(&funding, &utxo, &script)?;
                // A miner can pay a coinbase to any published address. It isn't a
                // channel payout and must not prevent recovery of unrelated payouts.
                if funding.is_coinbase() {
                    continue;
                }
                found.push(Found {
                    outpoint,
                    index,
                    value_sat: utxo.value,
                    confirmed: utxo.status.confirmed,
                    kind: if n == 0 { "p2wpkh" } else { "p2wsh-anchor" },
                    anchor: n != 0,
                    key: Key::new(&branch, index, &secp)?,
                });
            }
        }
    }
    branch.private_key.non_secure_erase();
    check_stop()?;
    found.sort_by_key(|f| f.outpoint);
    Ok(Scan {
        backend,
        network,
        found,
    })
}

// ldk-node's on-chain wallet uses the mnemonic master directly, NOT the
// re-rooted LDK channel key. External address zero is in every fresh restore.
pub fn hub_receive_address(mnemonic: &Mnemonic, network: Network) -> Result<Address> {
    let seed = Zeroizing::new(mnemonic.to_seed(""));
    let secp = Secp256k1::new();
    let mut master = Xpriv::new_master(network, seed.as_ref())?;
    let coin = if network == Network::Bitcoin { 0 } else { 1 };
    let path = [
        ChildNumber::from_hardened_idx(84)?,
        ChildNumber::from_hardened_idx(coin)?,
        ChildNumber::from_hardened_idx(0)?,
        ChildNumber::from_normal_idx(0)?,
        ChildNumber::from_normal_idx(0)?,
    ];
    let derived = master.derive_priv(&secp, &path);
    master.private_key.non_secure_erase();
    let mut child = derived?;
    let key = CompressedPublicKey(child.private_key.public_key(&secp));
    child.private_key.non_secure_erase();
    Ok(Address::p2wpkh(&key, network))
}

impl Scan {
    // Never consult another service with recovery data. Refuse an unavailable
    // or excessive estimate instead of allowing an unbounded automatic spend.
    pub fn fee_rate(&self) -> Result<u64> {
        let estimates: std::collections::BTreeMap<u16, f64> =
            self.backend.json("/fee-estimates")?;
        let rate = match estimates.get(&6) {
            Some(rate) => *rate,
            // An isolated regression chain commonly has no estimator history.
            None if estimates.is_empty() && self.network == Network::Regtest => {
                println!("Regtest has no fee history; using 1 sat/vB.");
                1.0
            }
            None => anyhow::bail!("no six-block fee estimate available; funds not swept"),
        };
        ensure!(
            rate.is_finite() && rate > 0.0 && rate <= 100.0,
            "fee estimate outside safe range (maximum 100 sat/vB); funds not swept"
        );
        Ok(rate.ceil() as u64)
    }

    pub fn outputs(&self) -> &[Found] {
        &self.found
    }
    pub fn sweep(&self, destination: &Address, fee_rate_sat_vb: u64) -> Result<Plan> {
        ensure!(
            destination
                .as_unchecked()
                .is_valid_for_network(self.network),
            "wrong destination network"
        );
        let inputs = economic_inputs(&self.found, fee_rate_sat_vb)?;
        let skipped = self.found.iter().filter(|f| f.confirmed).count() - inputs.len();
        if skipped > 0 {
            eprintln!("Leaving {skipped} confirmed output(s) unspent: their value does not cover the estimated input fee at {fee_rate_sat_vb} sat/vB.");
        }
        for f in &inputs {
            self.backend.confirmed_unspent(f.outpoint)?;
        }
        sign(&inputs, destination, fee_rate_sat_vb)
    }
    pub fn broadcast(&self, plan: &Plan, before_post: impl FnOnce() -> Result<()>) -> Result<Txid> {
        self.backend.chain(self.network)?;
        for input in &plan.tx.input {
            self.backend.confirmed_unspent(input.previous_output)?;
        }
        let expected = plan.tx.compute_txid();
        let request = self
            .backend
            .client
            .post(format!("{}/tx", self.backend.base))
            .body(hex::encode(consensus::serialize(&plan.tx)));
        before_post()?;
        let result = self.backend.bytes(request, 128).with_context(|| {
            format!("broadcast not acknowledged; check {expected} before retrying")
        })?;
        let acknowledged = std::str::from_utf8(&result)
            .ok()
            .and_then(|s| Txid::from_str(s.trim()).ok());
        ensure!(
            acknowledged == Some(expected),
            "Esplora broadcast response does not match; check {expected} before retrying"
        );
        Ok(expected)
    }
}
// A valid address checksum/network is not sufficient: P2A and future witness
// programs aren't private wallet destinations, and a Taproot key must lift to a point.
pub fn validate_sweep_destination(destination: &Address) -> Result<()> {
    use bitcoin::AddressType::*;
    match destination.address_type() {
        Some(P2pkh | P2sh | P2wpkh | P2wsh) => Ok(()),
        Some(P2tr) => {
            let witness = destination.witness_program().context("missing Taproot program")?;
            bitcoin::secp256k1::XOnlyPublicKey::from_slice(witness.program().as_bytes())
                .context("unspendable Taproot sweep destination")?;
            Ok(())
        }
        _ => anyhow::bail!("sweep destination must be a supported wallet address, not an anchor or unknown witness program"),
    }
}
// Use the very same conservative witness sizes for coin selection and proposal fees.
fn estimated_input(f: &Found) -> TxIn {
    // BIP68 relative height of 1 for the keyed anchor script. Reserve maximum
    // signature size before signing, so DER length cannot underpay the fee.
    let mut witness = Witness::new();
    witness.push([0u8; 73]);
    if f.anchor {
        witness.push(f.key.redeem.as_bytes());
    } else {
        witness.push(f.key.public.to_bytes());
    }
    TxIn {
        previous_output: f.outpoint,
        sequence: if f.anchor {
            Sequence::from_height(1)
        } else {
            Sequence::ENABLE_RBF_NO_LOCKTIME
        },
        script_sig: ScriptBuf::new(),
        witness,
    }
}
fn economic_inputs(found: &[Found], rate: u64) -> Result<Vec<&Found>> {
    ensure!(rate > 0, "zero fee rate");
    let mut inputs = Vec::new();
    for f in found.iter().filter(|f| f.confirmed) {
        let marginal_fee = estimated_input(f)
            .segwit_weight()
            .to_vbytes_ceil()
            .checked_mul(rate)
            .context("fee overflow")?;
        if f.value_sat > marginal_fee {
            inputs.push(f);
        }
    }
    ensure!(
        !inputs.is_empty(),
        "no economical confirmed payout outputs at this fee rate"
    );
    Ok(inputs)
}
fn sign(inputs: &[&Found], destination: &Address, rate: u64) -> Result<Plan> {
    validate_sweep_destination(destination)?;
    ensure!(!inputs.is_empty(), "no confirmed payout outputs");
    ensure!(rate > 0, "zero fee rate");
    let total = inputs.iter().try_fold(0u64, |sum, f| {
        sum.checked_add(f.value_sat).context("input value overflow")
    })?;
    ensure!(
        total <= Amount::MAX_MONEY.to_sat(),
        "input total exceeds money supply"
    );
    let mut tx = Transaction {
        version: transaction::Version::TWO,
        lock_time: absolute::LockTime::ZERO,
        input: inputs.iter().map(|f| estimated_input(f)).collect(),
        output: vec![TxOut {
            value: Amount::ZERO,
            script_pubkey: destination.script_pubkey(),
        }],
    };
    ensure!(
        tx.weight().to_wu() <= 400_000,
        "sweep exceeds standard transaction weight; not broadcasting"
    );
    let fee_sat = (tx.vsize() as u64)
        .checked_mul(rate)
        .context("fee overflow")?;
    ensure!(
        fee_sat <= total / 10,
        "estimated sweep fee exceeds 10% of selected funds; not broadcasting"
    );
    let value = Amount::from_sat(
        total
            .checked_sub(fee_sat)
            .ok_or_else(|| anyhow!("insufficient funds for fee"))?,
    );
    ensure!(
        value >= tx.output[0].script_pubkey.minimal_non_dust(),
        "sweep output would be dust"
    );
    tx.output[0].value = value;
    let secp = Secp256k1::new();
    let mut cache = SighashCache::new(&mut tx);
    for (i, f) in inputs.iter().enumerate() {
        let amount = Amount::from_sat(f.value_sat);
        let hash = if f.anchor {
            cache.p2wsh_signature_hash(i, &f.key.redeem, amount, EcdsaSighashType::All)?
        } else {
            cache.p2wpkh_signature_hash(i, &f.key.scripts()[0], amount, EcdsaSighashType::All)?
        };
        let sig = ecdsa::Signature::sighash_all(
            secp.sign_ecdsa(&Message::from_digest(hash.to_byte_array()), &f.key.secret),
        );
        let mut witness = Witness::new();
        witness.push(sig.serialize());
        if f.anchor {
            witness.push(f.key.redeem.as_bytes());
        } else {
            witness.push(f.key.public.to_bytes());
        }
        *cache.witness_mut(i).context("missing input")? = witness;
    }
    Ok(Plan { tx, fee_sat })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ldk_node::lightning::sign::KeysManager;

    fn fixture() -> Mnemonic {
        Mnemonic::from_entropy(&[42; 16]).unwrap()
    }
    fn sampled(index: u32, anchor: bool, value_sat: u64) -> Found {
        let secp = Secp256k1::new();
        let key = Key::new(
            &branch(&fixture(), Network::Regtest, &secp).unwrap(),
            index,
            &secp,
        )
        .unwrap();
        Found {
            key,
            index,
            anchor,
            value_sat,
            confirmed: true,
            kind: "test",
            outpoint: OutPoint::new(Txid::from_byte_array([76; 32]), index),
        }
    }

    #[test]
    fn response_deadline_spans_body_chunks_and_caps_bytes() {
        use std::{
            io::{BufRead, BufReader, Write},
            net::TcpListener,
            thread,
        };
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}", socket.local_addr().unwrap())).unwrap();
        let server = thread::spawn(move || {
            for drip in [true, false] {
                let (mut client, _) = socket.accept().unwrap();
                let mut reader = BufReader::new(&client);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                write!(
                    client,
                    "HTTP/1.1 200 OK\r\nContent-Length: 32\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
                for _ in 0..32 {
                    if client.write_all(b"x").is_err() {
                        break;
                    }
                    if drip {
                        thread::sleep(Duration::from_millis(40));
                    }
                }
            }
        });
        let backend = Backend::new(&url).unwrap();
        let error = backend
            .bytes(backend.get("/drip").timeout(Duration::from_millis(400)), 32)
            .unwrap_err();
        assert!(error.downcast_ref::<reqwest::Error>().unwrap().is_timeout());
        assert!(backend
            .bytes(backend.get("/too-big"), 31)
            .unwrap_err()
            .to_string()
            .contains("oversized"));
        server.join().unwrap();
    }

    #[test]
    fn every_script_matches_pinned_ldk() {
        let mnemonic = fixture();
        let secp = Secp256k1::new();
        let node_seed = Xpriv::new_master(Network::Regtest, &mnemonic.to_seed(""))
            .unwrap()
            .private_key
            .secret_bytes();
        let reference = KeysManager::new(&node_seed, 1, 1, true)
            .possible_v2_counterparty_closed_balance_spks(&secp);
        let branch = branch(&mnemonic, Network::Regtest, &secp).unwrap();
        let ours: Vec<_> = (0..u32::from(STATIC_PAYMENT_KEY_COUNT))
            .flat_map(|i| Key::new(&branch, i, &secp).unwrap().scripts())
            .collect();
        assert_eq!(reference, ours);
    }

    #[test]
    fn only_supported_wallet_destinations_can_be_signed() {
        use bitcoin::{WitnessProgram, WitnessVersion};
        let input = sampled(1, false, 50_000);
        let program = |v, bytes: &[u8]| {
            Address::from_witness_program(WitnessProgram::new(v, bytes).unwrap(), Network::Regtest)
        };
        let p2a = "bcrt1pfeesnyr2tx"
            .parse::<Address<_>>()
            .unwrap()
            .require_network(Network::Regtest)
            .unwrap();
        for dest in [
            p2a,
            program(WitnessVersion::V2, &[1; 32]),
            program(WitnessVersion::V1, &[0xff; 32]),
        ] {
            assert!(sign(&[&input], &dest, 1).is_err());
        }
        let (key, _) = input.key.public.0.x_only_public_key();
        let dest = program(WitnessVersion::V1, &key.serialize());
        assert_eq!(
            sign(&[&input], &dest, 1).unwrap().tx.output[0].script_pubkey,
            dest.script_pubkey()
        );
    }

    #[test]
    fn dust_inputs_do_not_consume_other_payouts() {
        let found = [sampled(1, false, 50_000), sampled(2, true, 330)];
        let dest = Address::from_script(&found[0].key.scripts()[0], Network::Regtest).unwrap();
        let both = sign(&[&found[0], &found[1]], &dest, 10).unwrap();
        let selected = economic_inputs(&found, 10).unwrap();
        let plan = sign(&selected, &dest, 10).unwrap();
        assert_eq!(plan.tx.input.len(), 1);
        assert_eq!(plan.tx.input[0].previous_output, found[0].outpoint);
        assert!(plan.tx.output[0].value > both.tx.output[0].value);
        assert_eq!(economic_inputs(&found, 1).unwrap().len(), 2);
        assert!(economic_inputs(&found[1..], 10).is_err());
        assert!(economic_inputs(&found, u64::MAX).is_err());
    }

    #[test]
    fn mixed_sweep_has_valid_signatures_and_witnesses() {
        let a = sampled(1, false, 20_000);
        let b = sampled(2, true, 30_000);
        let destination =
            Address::from_script(&sampled(3, false, 0).key.scripts()[0], Network::Regtest).unwrap();
        let inputs = [&a, &b];
        let plan = sign(&inputs, &destination, 7).unwrap();
        assert_eq!(plan.tx.version, transaction::Version::TWO);
        assert_eq!(plan.tx.input[1].sequence, Sequence::from_height(1));
        assert_eq!(plan.tx.output.len(), 1);
        assert_eq!(plan.tx.output[0].script_pubkey, destination.script_pubkey());
        assert_eq!(plan.tx.output[0].value.to_sat() + plan.fee_sat, 50_000);
        assert!(plan.fee_sat >= 7 * plan.tx.vsize() as u64);
        let mut cache = SighashCache::new(&plan.tx);
        let secp = Secp256k1::verification_only();
        for (i, f) in inputs.iter().enumerate() {
            let witness = plan.tx.input[i].witness.to_vec();
            assert_eq!(witness.len(), 2);
            let sig = ecdsa::Signature::from_slice(&witness[0]).unwrap();
            assert_eq!(sig.sighash_type, EcdsaSighashType::All);
            let amount = Amount::from_sat(f.value_sat);
            let hash = if f.anchor {
                assert_eq!(witness[1], f.key.redeem.to_bytes());
                cache
                    .p2wsh_signature_hash(i, &f.key.redeem, amount, sig.sighash_type)
                    .unwrap()
            } else {
                assert_eq!(witness[1], f.key.public.to_bytes());
                cache
                    .p2wpkh_signature_hash(i, &f.key.scripts()[0], amount, sig.sighash_type)
                    .unwrap()
            };
            secp.verify_ecdsa(
                &Message::from_digest(hash.to_byte_array()),
                &sig.signature,
                &f.key.public.0,
            )
            .unwrap();
        }
        assert!(sign(&[&a], &destination, u64::MAX).is_err());
        assert!(sign(&[&sampled(0, true, 120)], &destination, 1).is_err());
        assert!(sign(&[], &destination, 1).is_err());
        assert!(sign(&inputs, &destination, 0).is_err());
    }

    // A real loopback HTTP client against a controlled Esplora fixture. Only the
    // two derived addresses, public prevouts and chain ID may leave the scanner.
    #[test]
    fn read_only_discovery_and_stale_sweep() {
        use std::{
            io::{BufRead, BufReader, Write},
            net::TcpListener,
            thread,
        };
        let a = sampled(0, false, 50_000);
        let scripts = a.key.scripts();
        let destination = Address::from_script(&scripts[0], Network::Regtest).unwrap();
        let addresses = scripts
            .each_ref()
            .map(|s| Address::from_script(s, Network::Regtest).unwrap());
        let tx = Transaction {
            version: transaction::Version::TWO,
            lock_time: absolute::LockTime::ZERO,
            input: vec![TxIn {
                previous_output: a.outpoint,
                ..Default::default()
            }],
            output: scripts
                .into_iter()
                .map(|script_pubkey| TxOut {
                    value: Amount::from_sat(a.value_sat),
                    script_pubkey,
                })
                .collect(),
        };
        let id = tx.compute_txid();
        let mut responses = vec![(
            "/block-height/0".into(),
            genesis_block(Network::Regtest)
                .block_hash()
                .to_string()
                .into_bytes(),
        )];
        for (i, address) in addresses.iter().enumerate() {
            let mut rows = vec![
                serde_json::json!({"txid":id,"vout":i,"value":a.value_sat,"status":{"confirmed":i==0}}),
            ];
            let mut coinbase = tx.clone();
            coinbase.input[0].previous_output = OutPoint::null();
            if i == 0 {
                rows.push(serde_json::json!({"txid":coinbase.compute_txid(),"vout":i,"value":a.value_sat,"status":{"confirmed":true}}));
            }
            let json = serde_json::Value::Array(rows);
            responses.push((
                format!("/address/{address}/utxo"),
                json.to_string().into_bytes(),
            ));
            responses.push((format!("/tx/{id}/raw"), consensus::serialize(&tx)));
            if i == 0 {
                responses.push((
                    format!("/tx/{}/raw", coinbase.compute_txid()),
                    consensus::serialize(&coinbase),
                ));
            }
        }
        responses.push((
            format!("/tx/{id}/status"),
            br#"{"confirmed":true}"#.to_vec(),
        ));
        responses.push((
            format!("/tx/{id}/outspend/0"),
            br#"{"spent":false}"#.to_vec(),
        ));
        responses.push((
            "/block-height/0".into(),
            genesis_block(Network::Regtest)
                .block_hash()
                .to_string()
                .into_bytes(),
        ));
        responses.push((
            format!("/tx/{id}/status"),
            br#"{"confirmed":true}"#.to_vec(),
        ));
        responses.push((
            format!("/tx/{id}/outspend/0"),
            br#"{"spent":true}"#.to_vec(),
        ));
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}", socket.local_addr().unwrap())).unwrap();
        let server = thread::spawn(move || {
            for (path, body) in responses {
                let (mut client, _) = socket.accept().unwrap();
                let mut reader = BufReader::new(&client);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert_eq!(line, format!("GET {path} HTTP/1.1\r\n"));
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                write!(
                    client,
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                )
                .unwrap();
                client.write_all(&body).unwrap();
            }
        });
        let scan = discover(&fixture(), Network::Regtest, &url, 0, 1, || Ok(())).unwrap();
        assert_eq!(scan.outputs().len(), 2);
        let plan = scan.sweep(&destination, 2).unwrap();
        assert_eq!(plan.tx.input.len(), 1);
        assert_eq!(plan.tx.input[0].previous_output, OutPoint::new(id, 0));
        assert!(scan
            .broadcast(&plan, || panic!("stale before POST"))
            .unwrap_err()
            .is::<StaleInput>());
        server.join().unwrap();
    }

    #[test]
    fn validates_index_endpoint_and_untrusted_prevout() {
        let url = Url::parse("http://localhost:1").unwrap();
        for (start, count) in [(0, 0), (1000, 1), (u32::MAX, 1)] {
            assert!(
                discover(&fixture(), Network::Regtest, &url, start, count, || Ok(()))
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("range")
            );
        }
        for bad in [
            "http://example.org",
            "https://user:pass@example.org",
            "https://example.org/?token=x",
        ] {
            assert!(Backend::new(&Url::parse(bad).unwrap()).is_err());
        }
        let f = sampled(1, false, 30_000);
        let spk = f.key.scripts()[0].clone();
        let tx = Transaction {
            version: transaction::Version::TWO,
            lock_time: absolute::LockTime::ZERO,
            input: vec![TxIn {
                previous_output: f.outpoint,
                ..Default::default()
            }],
            output: vec![TxOut {
                value: Amount::from_sat(f.value_sat),
                script_pubkey: spk.clone(),
            }],
        };
        let mut utxo = Utxo {
            txid: tx.compute_txid(),
            vout: 0,
            value: f.value_sat,
            status: Status { confirmed: true },
        };
        assert!(verify_prevout(&tx, &utxo, &spk).is_ok());
        assert!(verify_prevout(&tx, &utxo, &ScriptBuf::new()).is_err());
        utxo.value += 1;
        assert!(verify_prevout(&tx, &utxo, &spk).is_err());
        utxo.value -= 1;
        utxo.vout = 1;
        assert!(verify_prevout(&tx, &utxo, &spk).is_err());
        utxo.vout = 0;
        utxo.txid = Txid::all_zeros();
        assert!(verify_prevout(&tx, &utxo, &spk).is_err());
    }
}
