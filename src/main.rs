use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use clap::Parser;
use ldk_node;
use ldk_node::bip39::Mnemonic;
use ldk_node::bitcoin::hashes::Hash;
use ldk_node::bitcoin::secp256k1::PublicKey;
use ldk_node::bitcoin::Network;
use ldk_node::lightning::ln::channelmanager::PaymentId;
use ldk_node::lightning::ln::msgs::SocketAddress;
use ldk_node::payment::{ConfirmationStatus, PaymentKind};
use log::{error, info, LevelFilter};
use log4rs::append::file::FileAppender;
use log4rs::config::{Appender, Config, Logger, Root};
use log4rs::encode::pattern::PatternEncoder;
use url::Url;

mod balance;
mod scb;
mod seed_recovery;
mod seed_scan;
mod state;

use serde_json::{json, Value};
const REPORT_FILE: &str = "hub-recovery-report.jsonl";

use scb::EncodedChannelMonitorBackup;
use state::{ChannelState, State};

const LDK_DIR: &str = "./ldk_data";
const LOG_FILE: &str = "hub-recovery.log";
const STATE_FILE: &str = "hub-recovery.state";
const DEFAULT_SCB_FILE: &str = "channel-backup.json";
const DEFAULT_SCB_ENCRYPTED_FILE: &str = "channel-backup.enc";
/// README section explaining how to run the recovery again. Linked rather
/// than inlined so the instructions can be updated without a new release.
const RERUN_DOCS_URL: &str = "https://github.com/getAlby/hub-recovery#running-the-recovery-again";
/// README section explaining what to do if a peer's address has changed.
const PEER_ADDRESS_DOCS_URL: &str =
    "https://github.com/getAlby/hub-recovery#if-a-peers-address-has-changed";
/// How long to wait for the Esplora server to know a withdrawal after LDK was
/// asked to broadcast it.
const WITHDRAWAL_BROADCAST_WAIT: Duration = Duration::from_secs(60);

#[derive(Parser)]
struct Args {
    /// Seed phrase. If you do not provide a value, you will be prompted to enter it.
    #[arg(short = 's', long)]
    seed: Option<String>,

    /// Path to the Alby Hub static channel backup file.
    #[arg(short = 'b', long)]
    backup_file: Option<String>,

    /// Recover without a backup file: scan for eligible confirmed payouts and sweep
    /// them to your Hub wallet. Channels that are still open are only closed
    /// if you pass their peers with --peer-address.
    #[arg(long, conflicts_with = "backup_file")]
    seed_only: bool,

    /// LDK network.
    #[arg(short = 'n', long, default_value = "bitcoin")]
    ldk_network: Network,

    /// Esplora server URL.
    #[arg(long, default_value = "https://electrs.getalbypro.com")]
    esplora_server: Url,

    /// Address of a channel peer. With a backup file, it is used instead of
    /// the address in the file (e.g. if the peer's address has changed).
    /// Without a backup file, the peer is asked to force-close all channels
    /// it has with your node. Can be repeated.
    #[arg(long = "peer-address", value_name = "NODE_ID@HOST:PORT")]
    peer_addresses: Vec<String>,

    /// Bitcoin address to send the recovered funds to. If you do not provide
    /// a value, you will be asked for one; without an address, the funds
    /// stay in the on-chain wallet of your recovery phrase.
    #[arg(long, value_name = "ADDRESS")]
    withdraw_address: Option<String>,

    /// Use the current working directory for local data instead of the
    /// directory where the executable is located.
    #[arg(long)]
    use_workdir: bool,

    /// Enable verbose output (trace level). The log file uses debug level by default.
    #[arg(short = 'v', action = clap::ArgAction::Count)]
    verbosity: u8,
}

fn setup_logging(verbosity: u8, dir: &Path) -> Result<()> {
    let level = match verbosity {
        0 => LevelFilter::Debug,
        _ => LevelFilter::Trace,
    };

    // Wallet diagnostics are private too, not just the machine-readable report.
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(dir.join(LOG_FILE))?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    let logfile = FileAppender::builder()
        .encoder(Box::new(PatternEncoder::new(
            "[{d(%Y-%m-%dT%H:%M:%S%.3f%z)} {l} {t}] {m}{n}",
        )))
        .build(dir.join(LOG_FILE))
        .context("failed to create log file appender")?;

    let config = Config::builder()
        .appender(Appender::builder().build("logfile", Box::new(logfile)))
        // HTTP traces can expose all derived addresses, even for an empty scan.
        .logger(Logger::builder().build("reqwest", LevelFilter::Warn))
        .logger(Logger::builder().build("hyper", LevelFilter::Warn))
        .logger(Logger::builder().build("hyper_util", LevelFilter::Warn))
        .logger(Logger::builder().build("h2", LevelFilter::Warn))
        .appender(Appender::builder().build(
            "closure_requests",
            Box::new(seed_recovery::ClosureRequestWatch),
        ))
        .build(
            Root::builder()
                .appender("logfile")
                .appender("closure_requests")
                .build(level),
        )
        .context("failed to create log configuration")?;

    log4rs::init_config(config).context("failed to initialize log4rs")?;

    Ok(())
}

fn prompt(p: &str) -> Result<String> {
    println!("{}", p);
    let mut input = String::new();
    anyhow::ensure!(
        io::stdin().read_line(&mut input)? != 0,
        "input closed; no confirmation or value received"
    );
    Ok(input.trim().to_string())
}

fn prompt_parse<T>(p: &str) -> Result<T>
where
    T: FromStr,
{
    loop {
        match prompt(p)?.parse::<T>() {
            Ok(v) => return Ok(v),
            Err(_) => println!("Incorrect input, try again"),
        }
    }
}

fn parse_peer_address(s: &str) -> Result<SocketAddress> {
    SocketAddress::from_str(s).map_err(|e| {
        anyhow!(
            "bad static channel backup: invalid peer address {}: {:?}",
            s,
            e
        )
    })
}

/// Parses `--peer-address` values of the form `<node_id>@<host>:<port>`.
fn parse_peer_address_overrides(values: &[String]) -> Result<HashMap<PublicKey, SocketAddress>> {
    values
        .iter()
        .map(|value| {
            let (node_id, address) = value.split_once('@').ok_or_else(|| {
                anyhow!(
                    "invalid --peer-address {}: expected <node_id>@<host>:<port>",
                    value
                )
            })?;
            let node_id = PublicKey::from_str(node_id)
                .with_context(|| format!("invalid node ID in --peer-address {}", value))?;
            let address = SocketAddress::from_str(address)
                .map_err(|e| anyhow!("invalid address in --peer-address {}: {:?}", value, e))?;
            Ok((node_id, address))
        })
        .collect()
}

/// Parses a withdrawal address and checks that it belongs to `network` and is
/// of a kind that a wallet can spend from.
fn parse_withdraw_address(s: &str, network: Network) -> Result<bitcoin::Address> {
    let address = s
        .trim()
        .parse::<bitcoin::Address<bitcoin::address::NetworkUnchecked>>()
        .map_err(|e| anyhow!("invalid Bitcoin address: {e}"))?
        .require_network(network)
        .map_err(|_| anyhow!("this is not a {network} address"))?;
    seed_scan::validate_sweep_destination(&address)
        .map_err(|_| anyhow!("this kind of address is not supported"))?;
    Ok(address)
}

/// Asks where to send the recovered funds. `None` keeps them in the Hub
/// on-chain wallet. End of input counts as an empty line, so a run without a
/// terminal behaves as it did before this question existed.
fn prompt_withdraw_address(network: Network) -> Result<Option<bitcoin::Address>> {
    println!("Paste a Bitcoin address to receive the recovered funds (recommended). Or press Enter to keep them in the on-chain wallet of your recovery phrase:");
    loop {
        let mut input = String::new();
        io::stdin().read_line(&mut input)?;
        if input.trim().is_empty() {
            return Ok(None);
        }
        match parse_withdraw_address(&input, network) {
            Ok(address) => return Ok(Some(address)),
            Err(e) => println!(
                "{e:#}. Try again, or press Enter to keep the funds in the on-chain wallet of your recovery phrase:"
            ),
        }
    }
}

fn get_scb_path<P: AsRef<Path>>(dir: P, arg: Option<&str>) -> Result<Option<PathBuf>> {
    let dir = dir.as_ref();

    if let Some(p) = arg {
        return Ok(Some(dir.join(p)));
    }

    // A broken symlink is a supplied but unreadable backup, not consent to switch modes.
    let present = |name| match dir.join(name).symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    };
    let detected_default = if present(DEFAULT_SCB_FILE)? {
        Some(DEFAULT_SCB_FILE)
    } else if present(DEFAULT_SCB_ENCRYPTED_FILE)? {
        Some(DEFAULT_SCB_ENCRYPTED_FILE)
    } else {
        None
    };

    let prompt_str = match detected_default {
        Some(p) => format!(
            "Enter static channel backup filename (press enter to use default filename: \"{}\"):",
            p
        ),
        None => {
            "Enter your static channel backup filename, or press Enter if you have no backup file:"
                .to_string()
        }
    };

    loop {
        let p = prompt(&prompt_str)?;
        if p.trim().is_empty() {
            if let Some(d) = detected_default {
                break Ok(Some(dir.join(d)));
            } else {
                println!("No backup file: the tool can try to recover your funds with only your recovery phrase. This does not work for every channel.");
                anyhow::ensure!(
                    prompt("Type SCAN to continue, or press Enter to cancel:")? == "SCAN",
                    "phrase-only scan not authorized"
                );
                break Ok(None);
            }
        }

        let path = PathBuf::from(&p);
        if path.try_exists()? {
            break Ok(Some(path));
        } else if dir.join(&p).try_exists()? {
            break Ok(Some(dir.join(&p)));
        } else {
            anyhow::bail!(
                "static channel backup not found: {} (not falling back to seed-only)",
                p
            );
        }
    }
}

fn record(report: &mut File, event: Value) -> Result<()> {
    serde_json::to_writer(&mut *report, &event)?;
    writeln!(report)?;
    report.flush()?;
    Ok(())
}

fn run(args: &Args, dir: &Path) -> Result<()> {
    // Reject unsafe transport before LDK or the scanner can contact it.
    seed_scan::validate_endpoint(&args.esplora_server)?;
    let mut overrides = parse_peer_address_overrides(&args.peer_addresses)?;
    let withdraw_arg = args
        .withdraw_address
        .as_deref()
        .map(|s| parse_withdraw_address(s, args.ldk_network))
        .transpose()
        .context("invalid --withdraw-address")?;
    println!("Stop Alby Hub, and keep it stopped until recovery exits. Never share your recovery phrase with a peer.");
    let mnemonic = match &args.seed {
        Some(words) => Mnemonic::parse(words).map_err(|_| anyhow!("invalid recovery phrase"))?,
        None => prompt_parse("Enter recovery phrase on this trusted computer:")?,
    };
    let node_id = scb::recovery_node_id(&mnemonic)?;
    println!("Recovery node ID: {node_id}");
    let path = if args.seed_only {
        None
    } else {
        get_scb_path(dir, args.backup_file.as_deref())?
    };
    // Without a backup file, the peers to contact can only come from the user.
    if path.is_none() && overrides.is_empty() && !args.seed_only {
        overrides = seed_recovery::prompt_peer_addresses()?;
    }
    let scb = if let Some(path) = path {
        let scb = scb::load_scb_guess_type(path, &mnemonic)
            .context("failed to load static channel backup (not falling back to seed-only)")?;
        anyhow::ensure!(
            !scb.channels.is_empty() && !scb.monitors.is_empty(),
            "backup file contains no channels or no monitors"
        );
        if let Some(ref expected) = scb.node_id {
            anyhow::ensure!(
                expected
                    .parse::<PublicKey>()
                    .context("invalid node ID in backup file")?
                    == node_id,
                "recovery phrase does not match the node ID in the backup file"
            );
        }
        for peer in overrides.keys() {
            anyhow::ensure!(
                scb.channels
                    .iter()
                    .any(|c| c.peer_id.parse::<PublicKey>().ok() == Some(*peer)),
                "override for peer {peer} is not in this backup file; contact that peer directly"
            );
        }
        println!("For channels missing from this backup file, contact their peer or LSP directly. Ask for a latest-state force-close and its transaction ID; never share your recovery phrase.");
        println!("Channels in the backup file whose peers may irreversibly close them (on-chain fees apply):");
        for ch in &scb.channels {
            println!("  channel {} — peer {}", ch.channel_id, ch.peer_id);
        }
        println!("A contacted peer may close other channels it has with this node ID.");
        Some(scb)
    } else {
        None
    };
    // Asked before anything irreversible happens, so that the rest of the
    // recovery can run unattended.
    let withdraw = match withdraw_arg {
        Some(address) => Some(address),
        None => prompt_withdraw_address(args.ldk_network)?,
    };
    match &withdraw {
        Some(address) => {
            println!("Recovered funds will be sent to {address}. Check that this address is correct; press Ctrl-C now if it is not.");
            println!("Funds that are already in the on-chain wallet of your recovery phrase are sent there too.");
        }
        None => println!("Recovered funds will stay in the on-chain wallet of your recovery phrase. To use them, restore the phrase in Alby Hub."),
    }
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut report = options
        .open(dir.join(REPORT_FILE))
        .context("could not create a fresh recovery report")?;
    println!(
        "Private recovery report: {}",
        dir.join(REPORT_FILE).display()
    );
    record(
        &mut report,
        json!({"event":"start", "network":args.ldk_network.to_string(), "backup":scb.is_some(), "node_id":node_id.to_string(), "withdraw_address":withdraw.as_ref().map(|a| a.to_string())}),
    )?;
    let (tx, rx) = mpsc::channel();
    ctrlc::set_handler(move || {
        let _ = tx.send(());
    })
    .context("installing Ctrl-C handler")?;
    // The two recoveries are separate: a backup file is taken to hold all
    // channels, so no phrase scan follows it. Run again without one to scan.
    let Some(scb) = scb else {
        return seed_recovery::recover_from_seed(
            args,
            dir,
            &mnemonic,
            &overrides,
            withdraw.as_ref(),
            &mut report,
            &rx,
        );
    };
    match recover_from_backup_file(
        args,
        dir,
        &mnemonic,
        scb,
        overrides,
        withdraw.as_ref(),
        &mut report,
        &rx,
    ) {
        Ok(BackupFileOutcome::Complete) => {
            println!("Recovery completed successfully. If you had channels that are not in this backup file, run again in a new folder without a backup file.");
            Ok(())
        }
        Ok(BackupFileOutcome::WaitingForOfflinePeer | BackupFileOutcome::Interrupted) => Ok(()),
        Err(e) => {
            let _ = record(
                &mut report,
                json!({"event":"stage_failed", "stage":"backup"}),
            );
            Err(e)
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BackupFileOutcome {
    Complete,
    WaitingForOfflinePeer,
    Interrupted,
}

fn recover_from_backup_file(
    args: &Args,
    dir: &Path,
    mnemonic: &Mnemonic,
    scb: scb::StaticChannelBackup,
    peer_address_overrides: HashMap<PublicKey, SocketAddress>,
    withdraw: Option<&bitcoin::Address>,
    report: &mut File,
    rx: &mpsc::Receiver<()>,
) -> Result<BackupFileOutcome> {
    let mut state = State::default();
    for ch in &scb.channels {
        record(
            report,
            json!({"event":"backup_channel", "channel_id":ch.channel_id, "peer_id":ch.peer_id, "funding_tx_id":ch.funding_tx_id}),
        )?;
    }
    info!("initializing recovery state");
    scb.channels.iter().for_each(|ch| {
        state.set_channel_state(&ch.peer_id, &ch.channel_id, ChannelState::Pending);
    });
    state
        .save(dir.join(STATE_FILE))
        .context("failed to save recovery state")?;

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

    // The folder is guaranteed to be unused (see `find_previous_run_data`), so
    // LDK starts with these monitors and an empty channel manager. That is what
    // makes restoring outdated monitors safe; see "How the recovery works" in
    // the README.
    builder.restore_encoded_channel_monitors(
        scb.monitors
            .into_iter()
            .map(EncodedChannelMonitorBackup::into)
            .collect(),
    );

    let node = Arc::new(builder.build().context("failed to instantiate LDK node")?);

    node.start().context("failed to start LDK node")?;

    println!("Synchronizing wallets...");
    if let Err(e) = node.sync_wallets() {
        node.stop()
            .context("stopping node after initial synchronization failed")?;
        return Err(e)
            .context("initial synchronization failed; no peer connections were requested");
    }
    let mut synced = true;

    let mut connected_peers = HashSet::new();
    let mut failed_peers = HashSet::new();

    println!(
        "Found {} channel(s) in the backup file.",
        scb.channels.len()
    );

    // NOTE: simply connecting to peers with channel monitors but an empty channel manager
    // will request channels to be force closed
    let mut interrupted = rx.try_recv().is_ok();
    println!("Connecting to peers...");
    for ch in &scb.channels {
        if interrupted {
            break;
        }
        if connected_peers.contains(&ch.peer_id) {
            continue;
        }

        let pkey = PublicKey::from_str(&ch.peer_id).context(format!(
            "bad static channel backup: invalid peer ID: {}",
            ch.peer_id
        ))?;
        // A missing or invalid address (e.g. the backup was made without the
        // peer's address) only fails this peer, the other channels are still
        // recovered.
        let peer_addr = match peer_address_overrides.get(&pkey) {
            Some(address) => address.clone(),
            None => match parse_peer_address(&ch.peer_socket_address) {
                Ok(address) => address,
                Err(e) => {
                    error!("no valid address for peer {}: {:#}", ch.peer_id, e);
                    failed_peers.insert(pkey);
                    continue;
                }
            },
        };

        if rx.try_recv().is_ok() {
            interrupted = true;
            break;
        }
        info!("connecting to peer {} {}", peer_addr, ch.peer_id);
        if let Err(e) = node.connect(pkey, peer_addr.clone(), true) {
            error!("failed to connect to peer {}: {}", ch.peer_id, e);
            failed_peers.insert(pkey);
        } else {
            info!("connected to peer {} {}", peer_addr, ch.peer_id);
            failed_peers.remove(&pkey);
            println!("     connected");
            connected_peers.insert(ch.peer_id.clone());
        }
    }

    if !failed_peers.is_empty() {
        println!("Failed to connect to the following peers:");
        for peer in &failed_peers {
            println!("  {}", peer);
        }
        println!("Please check the logs for details.");
        println!(
            "If a peer's address has changed, see: {}",
            PEER_ADDRESS_DOCS_URL
        );
    }

    for ch in &scb.channels {
        record(
            report,
            json!({"event":"peer_contact", "channel_id":ch.channel_id, "peer_id":ch.peer_id, "connected":connected_peers.contains(&ch.peer_id)}),
        )?;
    }
    // For all newly connected peers, update their channels' state.
    for ch in scb.channels.iter() {
        if connected_peers.contains(&ch.peer_id)
            && state
                .get_channel_state(&ch.peer_id, &ch.channel_id)
                .unwrap_or(ChannelState::Pending)
                == ChannelState::Pending
        {
            state.set_channel_state(&ch.peer_id, &ch.channel_id, ChannelState::PeerConnected);
        }
    }

    state
        .save(dir.join(STATE_FILE))
        .context("failed to save recovery state")?;

    if state.has_pending_channels() {
        println!("Some peers in the backup file were not reached. Contact them to request closure using their latest state.");
    }
    println!("Waiting for channel recovery to complete. This may take a while...");
    println!("You can stop this program by pressing Ctrl-C.");
    println!("To run the recovery again later, see: {}", RERUN_DOCS_URL);
    let mut outcome = BackupFileOutcome::Interrupted;

    let explorer_tx_base =
        balance::explorer_tx_base(args.ldk_network, args.esplora_server.as_str());
    let mut last_balance = Instant::now();
    let mut last_sync = Instant::now();
    while !interrupted {
        if rx.try_recv().is_ok() {
            println!("Stopping...");
            break;
        }

        let now = Instant::now();

        if now.duration_since(last_balance).as_secs() >= 3 {
            if balance::check_and_print_balances(&node, explorer_tx_base.as_deref(), &scb.channels)
                && synced
            {
                info!("no more pending funds, stopping the node");
                outcome = BackupFileOutcome::Complete;
                println!("Recovery from the backup file finished: LDK reports no pending monitored funds. This does not account for channels missing from the backup file.");
                println!(
                    "Your on-chain wallet now holds {} spendable sats.",
                    node.list_balances().spendable_onchain_balance_sats
                );
                break;
            }
            if synced && !failed_peers.is_empty() {
                let balances = node.list_balances();
                if only_offline_channels_remain(
                    &balances,
                    node.status().current_best_block.height,
                    &failed_peers,
                ) {
                    println!("Recovery from the backup file is incomplete: only channels awaiting an unreached peer's close remain. For unresolved channels, contact the peer and run the recovery again in a fresh folder after closure.");
                    outcome = BackupFileOutcome::WaitingForOfflinePeer;
                    break;
                }
            }
            last_balance = now;
        }

        if now.duration_since(last_sync).as_secs() >= 4 {
            info!("syncing wallets");
            if let Err(e) = node.sync_wallets() {
                synced = false;
                error!("failed to sync wallets: {:?}", e);
            } else {
                synced = true;
                info!("wallets synced");
            }
            last_sync = now;
        }

        loop {
            match node.next_event() {
                Some(event) => {
                    info!("event: {:?}", event);
                    node.event_handled()
                        .context("failed to acknowledge LDK event")?;
                }
                None => break,
            }
        }

        thread::sleep(Duration::from_millis(100));
    }

    // Also after a partial recovery (an unreached peer), so that what was
    // recovered does not wait for the rest. Not after Ctrl-C.
    let withdrawal = match withdraw {
        Some(dest) if outcome != BackupFileOutcome::Interrupted => withdraw_all(
            &node,
            dest,
            &args.esplora_server,
            explorer_tx_base.as_deref(),
            report,
            rx,
        ),
        Some(dest) => {
            println!("Stopped before the recovery finished: nothing was sent to {dest}. Funds recovered so far are in the on-chain wallet of your recovery phrase. To send them, run again in a new folder with the same address.");
            Ok(())
        }
        None => Ok(()),
    };

    info!("stopping node");
    node.stop().context("failed to stop LDK node")?;
    withdrawal?;
    record(
        report,
        json!({"event":"backup_finished", "no_pending_monitored_funds":outcome == BackupFileOutcome::Complete, "wallet_spendable_sat":node.list_balances().spendable_onchain_balance_sats}),
    )?;
    Ok(outcome)
}

/// Sends everything in the node's on-chain wallet to `dest` and waits for the
/// transaction to confirm. A send that fails is reported to the user and is
/// not an error: the funds are then still in the on-chain wallet of the
/// recovery phrase.
fn withdraw_all(
    node: &ldk_node::Node,
    dest: &bitcoin::Address,
    esplora_server: &Url,
    explorer_tx_base: Option<&str>,
    report: &mut File,
    rx: &mpsc::Receiver<()>,
) -> Result<()> {
    let balance = node.list_balances().spendable_onchain_balance_sats;
    if balance == 0 {
        println!(
            "Nothing to send to {dest}: the on-chain wallet of your recovery phrase is empty."
        );
        return Ok(());
    }
    // A Ctrl-C that arrived since the last check must stop the send, not only
    // the wait for its confirmation.
    if rx.try_recv().is_ok() {
        println!("Stopped: nothing was sent to {dest}. The {balance} sats are in the on-chain wallet of your recovery phrase. To send them, run again in a new folder with the same address.");
        return Ok(());
    }
    let chain = seed_scan::CloseWatch::new(esplora_server)?;
    println!("Sending the {balance} sats in the on-chain wallet of your recovery phrase to {dest} (the network fee is deducted)...");
    record(
        report,
        json!({"event":"withdrawal_attempt", "destination":dest.to_string(), "wallet_spendable_sat":balance}),
    )?;
    // No channel is left that needs an anchor reserve, so nothing is retained.
    let txid = match node
        .onchain_payment()
        .send_all_to_address(dest, false, None)
    {
        Ok(txid) => txid,
        Err(e) => {
            error!("failed to send funds to {}: {:?}", dest, e);
            record(report, json!({"event":"withdrawal_failed"}))?;
            println!("Could not send the funds to {dest}: {e}. They are safe in the on-chain wallet of your recovery phrase. To try again, run the recovery in a new folder with the same address, or restore the phrase in Alby Hub to use the funds there.");
            return Ok(());
        }
    };
    info!("withdrawal {} to {}", txid, dest);
    let tx_link = match explorer_tx_base {
        Some(base) => format!("{base}{txid}"),
        None => txid.to_string(),
    };
    // LDK broadcasts in the background and only logs a failure, so `Ok` above
    // does not mean that the server has the transaction. Ask the server.
    let start = Instant::now();
    let mut known = false;
    while !known && start.elapsed() < WITHDRAWAL_BROADCAST_WAIT && rx.try_recv().is_err() {
        thread::sleep(Duration::from_secs(2));
        known = chain.knows_tx(txid).unwrap_or_else(|e| {
            error!("failed to look up withdrawal {}: {:#}", txid, e);
            false
        });
    }
    if !known {
        record(
            report,
            json!({"event":"withdrawal_unverified", "txid":txid.to_string()}),
        )?;
        println!("The transaction could not be verified on the server. Check it in a block explorer: {tx_link}");
        println!("If it is there, your funds are on their way to {dest}. If it is not, they are still in the on-chain wallet of your recovery phrase: run the recovery again in a new folder with the same address.");
        return Ok(());
    }
    record(
        report,
        json!({"event":"withdrawal_submitted", "txid":txid.to_string()}),
    )?;
    println!("  Sent: {tx_link}");
    println!("Waiting for the transaction to confirm. Your funds are already on their way, so you can stop with Ctrl-C.");
    let payment_id = PaymentId(txid.to_byte_array());
    let mut last_sync: Option<Instant> = None;
    loop {
        if rx.try_recv().is_ok() {
            println!("Stopping...");
            return Ok(());
        }
        if last_sync.map_or(true, |t| t.elapsed().as_secs() >= 4) {
            last_sync = Some(Instant::now());
            match node.sync_wallets() {
                Err(e) => error!("failed to sync wallets: {:?}", e),
                Ok(()) => {
                    let confirmed = node.payment(&payment_id).filter(|p| {
                        matches!(
                            p.kind,
                            PaymentKind::Onchain {
                                status: ConfirmationStatus::Confirmed { .. },
                                ..
                            }
                        )
                    });
                    if let Some(payment) = confirmed {
                        let sent_sat = payment.amount_msat.map(|msat| msat / 1000);
                        let fee_sat = payment.fee_paid_msat.map(|msat| msat / 1000);
                        record(
                            report,
                            json!({"event":"withdrawal_confirmed", "txid":txid.to_string(), "net_sat":sent_sat, "fee_sat":fee_sat}),
                        )?;
                        match (sent_sat, fee_sat) {
                            (Some(sent), Some(fee)) => {
                                println!("{sent} sats were sent to {dest} (fee {fee} sats).")
                            }
                            _ => println!("Your funds were sent to {dest}."),
                        }
                        return Ok(());
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn only_offline_channels_remain(
    balances: &ldk_node::BalanceDetails,
    height: u32,
    failed_peers: &HashSet<PublicKey>,
) -> bool {
    balances.pending_balances_from_channel_closures.iter().all(|sweep| matches!(sweep,
        ldk_node::PendingSweepBalance::AwaitingThresholdConfirmations { confirmation_height, .. } if height.saturating_sub(*confirmation_height) >= ldk_node::lightning::chain::channelmonitor::ANTI_REORG_DELAY))
        && !balances.lightning_balances.is_empty()
        && balances.lightning_balances.iter().all(|balance| matches!(balance,
            ldk_node::LightningBalance::ClaimableOnChannelClose { counterparty_node_id, .. } if failed_peers.contains(counterparty_node_id)))
}

#[derive(Debug)]
struct Cancelled;
impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("recovery interrupted")
    }
}
fn check_stop(rx: &mpsc::Receiver<()>) -> Result<()> {
    if matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)) {
        Ok(())
    } else {
        Err(anyhow::Error::msg(Cancelled))
    }
}

/// Returns the data left behind by a previous run in `dir`, if any.
///
/// Running again on top of that data is unsafe: LDK would reload the channel
/// manager persisted by the previous run, find the restored (outdated) channel
/// monitors without matching channels and force-close them by broadcasting our
/// outdated commitment transaction, which the peer can then penalize.
fn find_previous_run_data<P: AsRef<Path>>(dir: P) -> Vec<PathBuf> {
    let dir = dir.as_ref();
    [LDK_DIR, STATE_FILE, REPORT_FILE]
        .iter()
        .map(|p| dir.join(p.trim_start_matches("./")))
        .filter(|p| p.try_exists().unwrap_or(true))
        .collect()
}

fn print_folder_used_instructions(dir: &Path, found: &[PathBuf]) {
    eprintln!();
    eprintln!("This folder has already been used for a recovery attempt:");
    eprintln!("  {}", dir.display());
    eprintln!("Found:");
    for p in found {
        eprintln!("  {}", p.display());
    }
    eprintln!();
    eprintln!(
        "The recovery tool cannot be run twice in the same folder. Nothing has been changed."
    );
    eprintln!("To run the recovery again, follow the instructions here:");
    eprintln!("  {}", RERUN_DOCS_URL);
}

fn get_own_dir() -> Result<PathBuf> {
    Ok(std::env::current_exe()
        .context("failed to get own executable path")?
        .parent()
        .context("failed to get own executable directory")?
        .to_path_buf())
}

fn get_local_dir(use_cwd: bool) -> Result<PathBuf> {
    match use_cwd {
        true => Ok(std::env::current_dir().context("failed to get current working directory")?),
        false => get_own_dir(),
    }
}

fn main() {
    let args = Args::parse();

    let local_dir = match get_local_dir(args.use_workdir) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("failed to get recovery directory: {e:#}");
            std::process::exit(1);
        }
    };

    let previous_run_data = find_previous_run_data(&local_dir);
    if !previous_run_data.is_empty() {
        print_folder_used_instructions(&local_dir, &previous_run_data);
        std::process::exit(1);
    }

    if let Err(e) = setup_logging(args.verbosity, &local_dir) {
        eprintln!("failed to initialize log: {e:#}");
        std::process::exit(1);
    }
    if let Err(e) = run(&args, &local_dir) {
        error!("recovery failed: {:?}", e);

        eprintln!(
            "Recovery failed; error: {:#} (see the {} file for details)",
            e,
            local_dir.join(LOG_FILE).display()
        );
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NODE_ID: &str = "037e702144c4fa485d42f0f69864e943605823763866cf4bf619d2d2cf2eda420b";

    #[test]
    fn offline_peer_does_not_block_scan_or_abandon_active_sweeps() {
        use bitcoin::hashes::Hash;
        let peer = NODE_ID.parse().unwrap();
        let mut balances = ldk_node::BalanceDetails {
            total_onchain_balance_sats: 0,
            spendable_onchain_balance_sats: 0,
            total_anchor_channels_reserve_sats: 0,
            total_lightning_balance_sats: 0,
            pending_balances_from_channel_closures: vec![],
            lightning_balances: vec![ldk_node::LightningBalance::ClaimableOnChannelClose {
                channel_id: ldk_node::lightning::ln::types::ChannelId([1; 32]),
                counterparty_node_id: peer,
                funding_tx_id: bitcoin::Txid::all_zeros(),
                funding_tx_index: 0,
                amount_satoshis: 10000,
                transaction_fee_satoshis: 0,
                outbound_payment_htlc_rounded_msat: 0,
                outbound_forwarded_htlc_rounded_msat: 0,
                inbound_claiming_htlc_rounded_msat: 0,
                inbound_htlc_rounded_msat: 0,
            }],
        };
        let offline = HashSet::from([peer]);
        assert!(!only_offline_channels_remain(
            &balances,
            100,
            &HashSet::new()
        ));
        assert!(only_offline_channels_remain(&balances, 100, &offline));
        balances.pending_balances_from_channel_closures.push(
            ldk_node::PendingSweepBalance::AwaitingThresholdConfirmations {
                channel_id: None,
                amount_satoshis: 10000,
                confirmation_height: 100,
                latest_spending_txid: bitcoin::Txid::all_zeros(),
                confirmation_hash: bitcoin::BlockHash::all_zeros(),
                counterparty_node_id: None,
                funding_tx_id: None,
                funding_tx_index: None,
            },
        );
        assert!(!only_offline_channels_remain(&balances, 100, &offline));
        assert!(only_offline_channels_remain(&balances, 120, &offline));
    }

    #[test]
    fn test_parse_peer_address_overrides() {
        let overrides =
            parse_peer_address_overrides(&[format!("{}@1.2.3.4:9735", NODE_ID)]).unwrap();
        let node_id = PublicKey::from_str(NODE_ID).unwrap();
        assert_eq!(
            overrides.get(&node_id),
            Some(&SocketAddress::from_str("1.2.3.4:9735").unwrap())
        );

        assert!(parse_peer_address_overrides(&[]).unwrap().is_empty());
        assert!(parse_peer_address_overrides(&["1.2.3.4:9735".to_string()]).is_err());
        assert!(parse_peer_address_overrides(&["invalid@1.2.3.4:9735".to_string()]).is_err());
        assert!(parse_peer_address_overrides(&[format!("{}@", NODE_ID)]).is_err());
    }

    #[test]
    fn test_parse_withdraw_address() {
        const MAINNET: &str = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4";
        const TESTNET: &str = "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx";
        assert_eq!(
            parse_withdraw_address(&format!(" {MAINNET}\n"), Network::Bitcoin)
                .unwrap()
                .to_string(),
            MAINNET
        );
        // Signet and testnet share the address format.
        assert!(parse_withdraw_address(TESTNET, Network::Signet).is_ok());
        assert!(parse_withdraw_address(TESTNET, Network::Bitcoin).is_err());
        assert!(parse_withdraw_address(MAINNET, Network::Signet).is_err());
        // A changed character breaks the checksum.
        assert!(
            parse_withdraw_address(&MAINNET.replace("f3t4", "f3t5"), Network::Bitcoin).is_err()
        );
        assert!(parse_withdraw_address("", Network::Bitcoin).is_err());
        // Taproot is accepted; an anchor (P2A) address is not a wallet address.
        assert!(parse_withdraw_address(
            "bc1p5cyxnuxmeuwuvkwfem96lqzszd02n6xdcjrs20cac6yqjjwudpxqkedrcr",
            Network::Bitcoin
        )
        .is_ok());
        assert!(parse_withdraw_address("bc1pfeessrawgf", Network::Bitcoin).is_err());
    }
}
