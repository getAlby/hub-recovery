//! Recovery without a static channel backup file: optionally ask peers to
//! force-close, then scan for and sweep the payouts with the recovery phrase.
//!
//! Nothing here runs when a backup file is used; see
//! `recover_from_backup_file` in `main.rs`.
use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::{mpsc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use ldk_node::bip39::Mnemonic;
use ldk_node::bitcoin::secp256k1::PublicKey;
use ldk_node::lightning::ln::msgs::SocketAddress;
use log::{error, info};
use serde_json::json;

use crate::{
    balance, check_stop, parse_peer_address_overrides, record, seed_scan, withdraw_all, Args,
    Cancelled, LDK_DIR,
};

/// How long to wait for a peer's `channel_reestablish` messages after connecting.
const CLOSURE_REQUEST_WAIT: Duration = Duration::from_secs(20);
/// Once a peer has named a channel, stop waiting after this long without another.
const CLOSURE_REQUEST_QUIET: Duration = Duration::from_secs(5);
const CLOSE_POLL_INTERVAL: Duration = Duration::from_secs(20);
/// Peers normally broadcast right away; the rest is waiting for a block.
const CLOSE_WAIT_LIMIT: Duration = Duration::from_secs(3 * 60 * 60);

/// Channel IDs from LDK's "Sending bogus ChannelReestablish" log lines.
///
/// Without a backup file this is the only place the channel IDs appear: LDK answers
/// a peer's `channel_reestablish` for a channel we don't know by itself and
/// does not report it through an event. The wording of that line belongs to
/// LDK, so `ldk-node` is pinned to a revision in `Cargo.toml`.
static CLOSURE_REQUESTS: Mutex<Vec<String>> = Mutex::new(Vec::new());
const CLOSURE_REQUEST_LOG_PREFIX: &str = "Sending bogus ChannelReestablish for unknown channel ";

fn closure_request_channel_id(message: &str) -> Option<&str> {
    let start = message.find(CLOSURE_REQUEST_LOG_PREFIX)? + CLOSURE_REQUEST_LOG_PREFIX.len();
    let id = message[start..].split_whitespace().next()?;
    (id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())).then_some(id)
}

/// Log appender that collects the channel IDs peers were asked to close.
#[derive(Debug)]
pub struct ClosureRequestWatch;
impl log4rs::append::Append for ClosureRequestWatch {
    fn append(&self, record: &log::Record) -> anyhow::Result<()> {
        let message = record.args().to_string();
        if let Some(id) = closure_request_channel_id(&message) {
            CLOSURE_REQUESTS.lock().unwrap().push(id.to_string());
        }
        Ok(())
    }
    fn flush(&self) {}
}

/// Asks for the peers to contact when there is no backup file to take them from.
/// End of input counts as an empty line, so piped input can stop after "SCAN".
pub fn prompt_peer_addresses() -> Result<HashMap<PublicKey, SocketAddress>> {
    println!("Without a backup file, the tool does not know your channel peers. To close channels that are still open, enter the address of each peer as <node_id>@<host>:<port>, one per line. A contacted peer force-closes every channel it has with this node ID (irreversible, on-chain fees apply).");
    println!("Find a node's address on https://amboss.space or in https://getalby.com/api/internal/channel_suggestions.");
    println!("Press Enter on an empty line when you are done, or right away to only scan for channels that are already closed.");
    let mut peers = HashMap::new();
    loop {
        let mut input = String::new();
        io::stdin().read_line(&mut input)?;
        let input = input.trim();
        if input.is_empty() {
            return Ok(peers);
        }
        match parse_peer_address_overrides(&[input.to_string()]) {
            Ok(parsed) => {
                peers.extend(parsed);
                println!(
                    "{} peer(s) entered. Enter another, or press Enter to continue:",
                    peers.len()
                );
            }
            Err(e) => println!("{e:#}. Try again, or press Enter to continue:"),
        }
    }
}

/// Runs the recovery without a backup file. `peers` may be empty, in which case
/// only channels that are already closed are found.
pub fn recover_from_seed(
    args: &Args,
    dir: &Path,
    mnemonic: &Mnemonic,
    peers: &HashMap<PublicKey, SocketAddress>,
    withdraw: Option<&bitcoin::Address>,
    report: &mut File,
    rx: &mpsc::Receiver<()>,
) -> Result<()> {
    let mut stage = "peer_closures";
    let mut steps = || -> Result<()> {
        if !peers.is_empty() {
            let requested = request_peer_closures(args, dir, mnemonic, peers, report, rx)?;
            wait_for_closes(args, &requested, report, rx)?;
        }
        stage = "seed_scan";
        let closing_lines =
            scan_and_sweep(args, mnemonic, !peers.is_empty(), withdraw, report, rx)?;
        if let Some(dest) = withdraw {
            stage = "wallet_withdrawal";
            // The payouts are recovered at this point, so a failure here is
            // reported to the user and does not fail the recovery.
            if let Err(e) = withdraw_wallet_funds(args, dir, mnemonic, dest, report, rx) {
                if e.is::<Cancelled>() {
                    return Err(e);
                }
                error!("failed to send the on-chain wallet funds: {:?}", e);
                record(report, json!({"event":"wallet_withdrawal_failed"}))?;
                println!("Could not check the on-chain wallet of your recovery phrase for other funds: {e:#}. If it holds funds, run again in a new folder with the same address, or restore the phrase in Alby Hub to use them.");
            }
        }
        for line in closing_lines {
            println!("{line}");
        }
        Ok(())
    };
    match steps() {
        Err(e) if e.is::<Cancelled>() => Ok(()),
        Err(e) => {
            let _ = record(report, json!({"event":"stage_failed", "stage":stage}));
            Err(e)
        }
        Ok(()) => Ok(()),
    }
}

fn sleep_unless_stopped(rx: &mpsc::Receiver<()>, duration: Duration) -> Result<()> {
    let end = Instant::now() + duration;
    while Instant::now() < end {
        check_stop(rx)?;
        thread::sleep(Duration::from_millis(100));
    }
    check_stop(rx)
}

/// Starts an LDK node with this recovery phrase and no channels.
fn start_node(args: &Args, dir: &Path, mnemonic: &Mnemonic) -> Result<ldk_node::Node> {
    let mut builder = ldk_node::Builder::new();
    builder
        .set_entropy_bip39_mnemonic(mnemonic.clone(), None)
        .set_network(args.ldk_network)
        .set_storage_dir_path(
            dir.join(LDK_DIR)
                .to_str()
                .ok_or(anyhow!("invalid LDK path"))?
                .to_string(),
        )
        .set_chain_source_esplora(
            args.esplora_server
                .to_string()
                .trim_end_matches('/')
                .to_string(),
            None,
        )
        .set_log_facade_logger();
    let node = builder.build().context("failed to instantiate LDK node")?;
    node.start().context("failed to start LDK node")?;
    Ok(node)
}

/// Sends the funds that are already in the on-chain wallet of the recovery
/// phrase to `dest`. The payouts are swept straight to `dest` and never pass
/// through that wallet, so without this step its funds would stay behind.
fn withdraw_wallet_funds(
    args: &Args,
    dir: &Path,
    mnemonic: &Mnemonic,
    dest: &bitcoin::Address,
    report: &mut File,
    rx: &mpsc::Receiver<()>,
) -> Result<()> {
    check_stop(rx)?;
    println!("Checking the on-chain wallet of your recovery phrase for other funds...");
    let node = start_node(args, dir, mnemonic)?;
    let result = node
        .sync_wallets()
        .context("failed to synchronize the on-chain wallet")
        .and_then(|()| {
            let explorer_tx_base =
                balance::explorer_tx_base(args.ldk_network, args.esplora_server.as_str());
            withdraw_all(
                &node,
                dest,
                &args.esplora_server,
                explorer_tx_base.as_deref(),
                report,
                rx,
            )
        });
    info!("stopping node");
    node.stop().context("failed to stop LDK node")?;
    result
}

/// Asks peers to force-close channels that are in no backup file.
///
/// A node with this recovery phrase and no channels connects to each peer. The
/// peer announces its channels with us in `channel_reestablish` messages, LDK
/// answers each with a bogus `channel_reestablish`, and the peer force-closes
/// with its latest state. We hold no commitment transaction, so nothing of
/// ours can be broadcast. Returns the channel IDs the peers were asked to close.
fn request_peer_closures(
    args: &Args,
    dir: &Path,
    mnemonic: &Mnemonic,
    peers: &HashMap<PublicKey, SocketAddress>,
    report: &mut File,
    rx: &mpsc::Receiver<()>,
) -> Result<Vec<String>> {
    println!(
        "Asking {} peer(s) to force-close their channels with this node. This cannot be undone.",
        peers.len()
    );
    let node = start_node(args, dir, mnemonic)?;

    let mut contact = || -> Result<Vec<String>> {
        let mut requested = Vec::new();
        for (peer, address) in peers {
            check_stop(rx)?;
            let seen = CLOSURE_REQUESTS.lock().unwrap().len();
            info!("connecting to peer {} {}", address, peer);
            let connected = match node.connect(*peer, address.clone(), false) {
                Ok(()) => {
                    info!("connected to peer {} {}", address, peer);
                    true
                }
                Err(e) => {
                    error!("failed to connect to peer {}: {}", peer, e);
                    false
                }
            };
            record(
                report,
                json!({"event":"peer_contact", "peer_id":peer.to_string(), "connected":connected}),
            )?;
            if !connected {
                println!("  {peer}: failed to connect. Check the address and the log, then try again in a new folder.");
                continue;
            }
            // The peer sends one `channel_reestablish` per channel right after connecting.
            let start = Instant::now();
            let mut count = seen;
            let mut last_new: Option<Instant> = None;
            while start.elapsed() < CLOSURE_REQUEST_WAIT
                && last_new.map_or(true, |t| t.elapsed() < CLOSURE_REQUEST_QUIET)
            {
                sleep_unless_stopped(rx, Duration::from_millis(200))?;
                let now = CLOSURE_REQUESTS.lock().unwrap().len();
                if now != count {
                    count = now;
                    last_new = Some(Instant::now());
                }
            }
            let ids: Vec<String> = CLOSURE_REQUESTS.lock().unwrap()[seen..].to_vec();
            if ids.is_empty() {
                println!(
                    "  {peer}: connected, but it did not report any open channel with this node."
                );
            } else {
                println!(
                    "  {peer}: connected, asked to close {} channel(s):",
                    ids.len()
                );
            }
            for id in ids {
                println!("    channel {id}");
                record(
                    report,
                    json!({"event":"closure_requested", "peer_id":peer.to_string(), "channel_id":id}),
                )?;
                if !requested.contains(&id) {
                    requested.push(id);
                }
            }
        }
        Ok(requested)
    };
    let requested = contact();
    info!("stopping node");
    node.stop().context("failed to stop LDK node")?;
    requested
}

/// Waits until the closes requested from peers are confirmed, so the phrase
/// scan that follows can find their payouts.
fn wait_for_closes(
    args: &Args,
    requested: &[String],
    report: &mut File,
    rx: &mpsc::Receiver<()>,
) -> Result<()> {
    if requested.is_empty() {
        return Ok(());
    }
    let watch = seed_scan::CloseWatch::new(&args.esplora_server)?;
    let mut pending = Vec::new();
    for id in requested {
        check_stop(rx)?;
        let bytes: [u8; 32] = hex::decode(id)
            .ok()
            .and_then(|b| b.try_into().ok())
            .context("invalid channel ID")?;
        match watch.funding_outpoint(&bytes)? {
            Some(funding) => pending.push((id.clone(), funding)),
            None => println!("Cannot find the funding transaction of channel {id}, so its close cannot be watched. If its payout is not found below, wait for the peer's close to confirm and run again in a new folder."),
        }
    }
    if pending.is_empty() {
        return Ok(());
    }
    println!("Waiting for {} channel close(s) to confirm. This can take a while. If you stop with Ctrl-C, run again later in a new folder to collect the payouts.", pending.len());
    let start = Instant::now();
    loop {
        let mut still_pending = Vec::new();
        for (id, funding) in pending {
            check_stop(rx)?;
            // A failed request is retried on the next round.
            match watch.confirmed_spend(funding) {
                Ok(Some(txid)) => {
                    println!("  channel {id}: closed by {txid}");
                    record(
                        report,
                        json!({"event":"close_confirmed", "channel_id":id, "funding":funding.to_string(), "txid":txid.to_string()}),
                    )?;
                }
                Ok(None) => still_pending.push((id, funding)),
                Err(e) => {
                    error!("failed to check funding output {}: {:#}", funding, e);
                    still_pending.push((id, funding));
                }
            }
        }
        pending = still_pending;
        if pending.is_empty() {
            return Ok(());
        }
        if start.elapsed() >= CLOSE_WAIT_LIMIT {
            println!("{} channel close(s) are still not confirmed. Scanning now; run again later in a new folder for the rest.", pending.len());
            return Ok(());
        }
        sleep_unless_stopped(rx, CLOSE_POLL_INTERVAL)?;
    }
}

/// Sweeps the payouts that are spendable now to `dest`, which is shown to the
/// user as `dest_name`. Returns the sweep transaction and the amount that
/// reaches `dest`, or `None` if no payout is worth the fee to sweep it.
fn sweep_spendable(
    scan: &mut seed_scan::Scan,
    dest: &bitcoin::Address,
    dest_name: &str,
    explorer_tx_base: Option<&str>,
    pass: u64,
    report: &mut File,
    rx: &mpsc::Receiver<()>,
) -> Result<Option<(bitcoin::Txid, u64)>> {
    check_stop(rx)?;
    let rate = scan.fee_rate()?;
    if !scan.can_sweep(rate) {
        println!("Nothing to sweep: the payout is smaller than the fee to sweep it at the current fee rate ({rate} sat/vB).");
        return Ok(None);
    }
    let plan = scan.sweep(dest, rate)?;
    anyhow::ensure!(
        plan.tx.output.len() == 1 && plan.tx.output[0].script_pubkey == dest.script_pubkey(),
        "unexpected sweep destination"
    );
    let txid = plan.tx.compute_txid();
    let net = plan.tx.output[0].value.to_sat();
    println!(
        "Sweeping {} sats to {} {} (fee {} sats)...",
        net, dest_name, dest, plan.fee_sat
    );
    info!("sweep {} spends {} payout(s)", txid, plan.tx.input.len());
    record(
        report,
        json!({"event":"sweep_proposed", "pass":pass, "txid":txid.to_string(), "destination":dest.to_string(), "fee_rate_sat_vb":rate, "net_sat":net, "fee_sat":plan.fee_sat, "inputs":plan.tx.input.iter().map(|i|i.previous_output.to_string()).collect::<Vec<_>>()}),
    )?;
    check_stop(rx)?;
    let sent = scan.broadcast(&plan, || {
        check_stop(rx)?;
        // Preserve the intended txid even if the server accepts the transaction but its reply is lost.
        record(
            report,
            json!({"event":"broadcast_attempt", "txid":txid.to_string()}),
        )?;
        check_stop(rx)
    })?;
    anyhow::ensure!(
        sent == txid,
        "Esplora returned a different transaction ID; verify broadcast manually"
    );
    record(
        report,
        json!({"event":"broadcast_submitted", "txid":sent.to_string()}),
    )?;
    println!(
        "  Sent: {}",
        match explorer_tx_base {
            Some(base) => format!("{base}{sent}"),
            None => sent.to_string(),
        }
    );
    scan.forget_swept(&plan);
    Ok(Some((sent, net)))
}

fn waiting_payouts(scan: &seed_scan::Scan) -> usize {
    scan.outputs().iter().filter(|o| !o.confirmed).count()
}

/// Waits until the payouts of channels whose closing transaction is not
/// confirmed yet can be spent. Returns whether any became spendable.
fn wait_for_spendable(scan: &mut seed_scan::Scan, rx: &mpsc::Receiver<()>) -> Result<bool> {
    if waiting_payouts(scan) == 0 {
        return Ok(false);
    }
    println!("Waiting for {} payout(s) to become spendable. This can take a while. You can stop with Ctrl-C and run again later in a new folder.", waiting_payouts(scan));
    let start = Instant::now();
    let mut any_spendable = false;
    loop {
        // A failed request is retried on the next round.
        match scan.refresh_waiting() {
            Ok(refreshed) => {
                for value in refreshed.spendable_sat {
                    println!("  {value} sats: now spendable");
                    any_spendable = true;
                }
                for value in refreshed.gone_sat {
                    println!("  {value} sats: the closing transaction is no longer known. Run again later in a new folder.");
                }
            }
            Err(e) => error!("failed to check waiting payouts: {:#}", e),
        }
        let waiting = waiting_payouts(scan);
        if waiting == 0 {
            return Ok(any_spendable);
        }
        if start.elapsed() >= CLOSE_WAIT_LIMIT {
            println!("{waiting} payout(s) are still not spendable. Run again later in a new folder to recover them.");
            return Ok(any_spendable);
        }
        sleep_unless_stopped(rx, CLOSE_POLL_INTERVAL)?;
    }
}

/// Waits until the sweeps are confirmed. Returns `false` if it gave up.
fn wait_for_sweeps(
    scan: &seed_scan::Scan,
    sweeps: &[(bitcoin::Txid, u64)],
    rx: &mpsc::Receiver<()>,
) -> Result<bool> {
    println!("Waiting for the sweep to confirm. Your funds are already on their way, so you can stop with Ctrl-C.");
    let start = Instant::now();
    loop {
        let confirmed = sweeps.iter().all(|(txid, _)| {
            scan.tx_confirmed(*txid)
                .unwrap_or_else(|e| {
                    error!("failed to check sweep {}: {:#}", txid, e);
                    None
                })
                .unwrap_or(false)
        });
        if confirmed {
            return Ok(true);
        }
        if start.elapsed() >= CLOSE_WAIT_LIMIT {
            println!("The sweep is still not confirmed. It can still confirm later; check the transaction above in a block explorer.");
            return Ok(false);
        }
        sleep_unless_stopped(rx, CLOSE_POLL_INTERVAL)?;
    }
}

/// Scans for the payouts and sweeps them. Returns the lines to print when the
/// whole recovery is done; they are empty unless a sweep was confirmed.
fn scan_and_sweep(
    args: &Args,
    mnemonic: &Mnemonic,
    peers_contacted: bool,
    withdraw: Option<&bitcoin::Address>,
    report: &mut File,
    rx: &mpsc::Receiver<()>,
) -> Result<Vec<String>> {
    let other_channels_hint = if peers_contacted {
        "If you have open channels with other peers, run again in a new folder with their addresses."
    } else {
        "If you have channels that are still open, run again in a new folder and enter the address of each channel peer (--peer-address <node_id>@<host>:<port>), or ask the peer to force-close."
    };
    check_stop(rx)?;
    let count = u32::from(ldk_node::lightning::sign::STATIC_PAYMENT_KEY_COUNT);
    println!("Scanning for your funds. This takes a few minutes.");
    record(
        report,
        json!({"event":"scan_started", "pass":1, "start":0, "count":count}),
    )?;
    let scan = seed_scan::discover(
        mnemonic,
        args.ldk_network,
        &args.esplora_server,
        0,
        count,
        || check_stop(rx),
    );
    check_stop(rx)?;
    let mut scan = scan?;
    for output in scan.outputs() {
        info!(
            "found payout {}: {} sats, index {}, {}, confirmed: {}",
            output.outpoint, output.value_sat, output.index, output.kind, output.confirmed
        );
        record(
            report,
            json!({"event":"seed_output", "pass":1, "outpoint":output.outpoint.to_string(), "value_sat":output.value_sat, "index":output.index, "kind":output.kind, "confirmed":output.confirmed}),
        )?;
    }
    record(
        report,
        json!({"event":"scan_finished", "pass":1, "matching_outputs":scan.outputs().len()}),
    )?;
    if scan.outputs().is_empty() {
        println!("No funds found. The scan only finds funds of channels that are closed.");
        println!("{other_channels_hint}");
        return Ok(Vec::new());
    }
    println!("Found {} payout(s) to recover:", scan.outputs().len());
    for output in scan.outputs() {
        println!(
            "  {} sats: {}",
            output.value_sat,
            if output.confirmed {
                "ready to sweep"
            } else {
                "channel was closed, waiting to become spendable"
            }
        );
    }
    // The payouts are swept straight to the user's address, if there is one.
    let (destination, dest_name) = match withdraw {
        Some(address) => (address.clone(), "your address"),
        None => (
            seed_scan::hub_receive_address(mnemonic, args.ldk_network)?,
            "your on-chain wallet",
        ),
    };
    let explorer_tx_base =
        balance::explorer_tx_base(args.ldk_network, args.esplora_server.as_str());
    let explorer_tx_base = explorer_tx_base.as_deref();

    // Sweep in two steps, so that a slow close does not hold back the payouts
    // that are spendable already.
    let mut sweeps = Vec::new();
    if scan.outputs().iter().any(|o| o.confirmed) {
        sweeps.extend(sweep_spendable(
            &mut scan,
            &destination,
            dest_name,
            explorer_tx_base,
            1,
            report,
            rx,
        )?);
    }
    if wait_for_spendable(&mut scan, rx)? {
        sweeps.extend(sweep_spendable(
            &mut scan,
            &destination,
            dest_name,
            explorer_tx_base,
            2,
            report,
            rx,
        )?);
    }
    if sweeps.is_empty() || !wait_for_sweeps(&scan, &sweeps, rx)? {
        return Ok(Vec::new());
    }
    let recovered: u64 = sweeps.iter().map(|(_, sats)| sats).sum();
    Ok(vec![
        format!(
            "Recovery completed successfully. {recovered} sats were recovered to {dest_name}{}.",
            match withdraw {
                Some(address) => format!(" {address}"),
                None => String::new(),
            }
        ),
        other_channels_hint.to_string(),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_closure_request_channel_id() {
        let id = "cf08dbfd1ee6cff5448d9bbfec6594fe6e07f6dec19d6c60cfeff140e4832364";
        assert_eq!(
            closure_request_channel_id(&format!(
                "Sending bogus ChannelReestablish for unknown channel {id} to force channel closure"
            )),
            Some(id)
        );
        assert_eq!(closure_request_channel_id("connected to peer"), None);
        assert_eq!(
            closure_request_channel_id(
                "Sending bogus ChannelReestablish for unknown channel abc to force channel closure"
            ),
            None
        );
    }
}
