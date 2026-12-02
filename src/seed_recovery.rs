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
    check_stop, parse_peer_address_overrides, record, seed_scan, Args, Cancelled, LDK_DIR,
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
/// does not report it through an event.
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
        scan_and_sweep(args, mnemonic, !peers.is_empty(), report, rx)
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

fn submit_sweep(
    scan: &seed_scan::Scan,
    dest: &bitcoin::Address,
    rate: u64,
    pass: u64,
    report: &mut File,
    rx: &mpsc::Receiver<()>,
) -> Result<()> {
    let plan = scan.sweep(dest, rate)?;
    anyhow::ensure!(
        plan.tx.output.len() == 1 && plan.tx.output[0].script_pubkey == dest.script_pubkey(),
        "unexpected sweep destination"
    );
    let txid = plan.tx.compute_txid();
    let net = plan.tx.output[0].value.to_sat();
    println!(
        "Sweep proposal: {} input(s), {} sats to {}, fee {} sats, txid {}.",
        plan.tx.input.len(),
        net,
        dest,
        plan.fee_sat,
        txid
    );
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
    println!("Submitted {sent}. Verify confirmation in your destination wallet.");
    Ok(())
}

fn scan_and_sweep(
    args: &Args,
    mnemonic: &Mnemonic,
    peers_contacted: bool,
    report: &mut File,
    rx: &mpsc::Receiver<()>,
) -> Result<()> {
    if peers_contacted {
        println!("The scan only finds payouts of channels that are closed. For channels of peers you did not enter, run again in a new folder with their addresses.");
    } else {
        println!("The scan only finds payouts of channels that are closed. To close channels that are still open, run again in a new folder with --peer-address <node_id>@<host>:<port> for each peer, or ask the peer to force-close.");
    }
    check_stop(rx)?;
    let pass = 1;
    let count = u32::from(ldk_node::lightning::sign::STATIC_PAYMENT_KEY_COUNT);
    println!("Scanning all {count} key indices. Eligible confirmed payouts will be swept to the on-chain wallet restored by this phrase.");
    record(
        report,
        json!({"event":"scan_started", "pass":pass, "start":0, "count":count}),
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
    let scan = scan?;
    for output in scan.outputs() {
        println!(
            "  {}: {} sats, index {}, {}, {}",
            output.outpoint,
            output.value_sat,
            output.index,
            output.kind,
            if output.confirmed {
                "confirmed"
            } else {
                "unconfirmed"
            }
        );
        record(
            report,
            json!({"event":"seed_output", "pass":pass, "outpoint":output.outpoint.to_string(), "value_sat":output.value_sat, "index":output.index, "kind":output.kind, "confirmed":output.confirmed}),
        )?;
    }
    println!(
        "{} matching unspent output(s) in this range. This is not a count of lost channels.",
        scan.outputs().len()
    );
    record(
        report,
        json!({"event":"scan_finished", "pass":pass, "matching_outputs":scan.outputs().len()}),
    )?;
    if scan.outputs().iter().any(|o| o.confirmed) {
        check_stop(rx)?;
        let destination = seed_scan::hub_receive_address(mnemonic, args.ldk_network)?;
        let rate = scan.fee_rate()?;
        submit_sweep(&scan, &destination, rate, pass, report, rx)?;
    }
    Ok(())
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
