use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Write};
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
use ldk_node::bitcoin::secp256k1::PublicKey;
use ldk_node::bitcoin::Network;
use ldk_node::lightning::ln::msgs::SocketAddress;
use log::{error, info, LevelFilter};
use log4rs::append::file::FileAppender;
use log4rs::config::{Appender, Config, Root};
use log4rs::encode::pattern::PatternEncoder;
use url::Url;

mod balance;
mod scb;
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

#[derive(Parser)]
struct Args {
    /// Seed phrase. If you do not provide a value, you will be prompted to enter it.
    #[arg(short = 's', long)]
    seed: Option<String>,

    /// Path to the Alby Hub static channel backup file.
    #[arg(short = 'b', long)]
    backup_file: Option<String>,

    /// Scan without a backup. Never starts an LDK node or connects to peers.
    #[arg(long, conflicts_with_all = ["backup_file", "peer_addresses", "confirm_force_close", "scan_seed"])]
    seed_only: bool,

    /// Scan after LDK finishes, or when only unreached peers are holding up recovery.
    #[arg(long)]
    scan_seed: bool,

    /// Confirm irreversible peer force-close requests for the listed backup channels.
    #[arg(long)]
    confirm_force_close: bool,

    /// First seed-derived static payment key index to inspect (inclusive).
    #[arg(long, default_value_t = 0)]
    scan_start: u32,

    /// Number of consecutive indices per scan.
    #[arg(long, default_value_t = 1000, value_parser = clap::value_parser!(u32).range(1..=1000))]
    scan_count: u32,

    /// Repeat the same scan until Ctrl-C, waiting this many seconds between passes.
    #[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(1..))]
    scan_interval: Option<u64>,

    /// Prepare a sweep to this wallet address; no broadcast without exact transaction approval.
    #[arg(long, requires = "fee_rate")]
    sweep_to: Option<bitcoin::Address<bitcoin::address::NetworkUnchecked>>,

    /// Fee in sat/vB for the seed sweep.
    #[arg(long, requires = "sweep_to", value_parser = clap::value_parser!(u64).range(1..))]
    fee_rate: Option<u64>,

    /// Authorize only the seed sweep with this exact reviewed transaction ID.
    #[arg(long, requires = "sweep_to")]
    approve_sweep: Option<bitcoin::Txid>,

    /// LDK network.
    #[arg(short = 'n', long, default_value = "bitcoin")]
    ldk_network: Network,

    /// Esplora server URL.
    #[arg(long, default_value = "https://electrs.getalbypro.com")]
    esplora_server: Url,

    /// Address of a channel peer, used instead of the address in the backup
    /// file (e.g. if the peer's address has changed). Can be repeated.
    #[arg(long = "peer-address", value_name = "NODE_ID@HOST:PORT")]
    peer_addresses: Vec<String>,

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

    let logfile = FileAppender::builder()
        .encoder(Box::new(PatternEncoder::new(
            "[{d(%Y-%m-%dT%H:%M:%S%.3f%z)} {l} {t}] {m}{n}",
        )))
        .build(dir.join(LOG_FILE))
        .context("failed to create log file appender")?;

    let config = Config::builder()
        .appender(Appender::builder().build("logfile", Box::new(logfile)))
        .build(Root::builder().appender("logfile").build(level))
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
        None => "Enter your static channel backup filename, or press Enter if you have no backup:"
            .to_string(),
    };

    loop {
        let p = prompt(&prompt_str)?;
        if p.trim().is_empty() {
            if let Some(d) = detected_default {
                break Ok(Some(dir.join(d)));
            } else {
                println!("Without a backup, only payouts from eligible peer-closed channels (v2 keys) can be found. This will not connect to peers or request closures. The configured Esplora server can link the scanned addresses.");
                anyhow::ensure!(
                    prompt(
                        "Type SCAN to use only your recovery phrase, or press Enter to cancel:"
                    )? == "SCAN",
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
            println!("File {} not found, please try again", p);
        }
    }
}

fn record(report: &mut File, event: Value) -> Result<()> {
    serde_json::to_writer(&mut *report, &event)?;
    writeln!(report)?;
    report.flush()?;
    Ok(())
}

fn sweep_destination(args: &Args, scanning: bool) -> Result<Option<bitcoin::Address>> {
    anyhow::ensure!(
        scanning
            || (args.scan_interval.is_none()
                && args.sweep_to.is_none()
                && args.scan_start == 0
                && args.scan_count == 1000),
        "scan options require --seed-only or --scan-seed"
    );
    anyhow::ensure!(
        u64::from(args.scan_start) + u64::from(args.scan_count) <= 1000,
        "scan range exceeds channel index limit"
    );
    args.sweep_to
        .clone()
        .map(|addr| addr.require_network(args.ldk_network))
        .transpose()
        .context("sweep destination does not match selected network")
}

fn run(args: &Args, dir: &Path) -> Result<()> {
    let overrides = parse_peer_address_overrides(&args.peer_addresses)?;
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
    let scanning = path.is_none() || args.scan_seed;
    let destination = sweep_destination(args, scanning)?;
    anyhow::ensure!(
        path.is_some() || (overrides.is_empty() && !args.confirm_force_close),
        "peer options require a static channel backup"
    );
    let backup = if let Some(path) = path {
        let scb = scb::load_scb_guess_type(path, &mnemonic)
            .context("failed to load static channel backup (not falling back to seed-only)")?;
        anyhow::ensure!(
            !scb.channels.is_empty() && !scb.monitors.is_empty(),
            "backup contains no channels or no monitors"
        );
        if let Some(ref expected) = scb.node_id {
            anyhow::ensure!(
                expected
                    .parse::<PublicKey>()
                    .context("invalid node ID in backup")?
                    == node_id,
                "recovery phrase does not match backup node ID"
            );
        }
        for peer in overrides.keys() {
            anyhow::ensure!(
                scb.channels
                    .iter()
                    .any(|c| c.peer_id.parse::<PublicKey>().ok() == Some(*peer)),
                "override for peer {peer} is not in this backup; contact that peer directly"
            );
        }
        println!("For channels missing from this backup, contact their peer or LSP directly. Ask for a latest-state force-close and its transaction ID; never share your recovery phrase.");
        println!("Backup channels whose peers may irreversibly close them (on-chain fees apply):");
        for ch in &scb.channels {
            println!("  channel {} — peer {}", ch.channel_id, ch.peer_id);
        }
        println!("This authorizes contacting the listed peers, not selective closure: a peer may close other channels it has with this node ID.");
        if !args.confirm_force_close && prompt("Type FORCE CLOSE to contact these peers and request closure, or press Enter to cancel:")? != "FORCE CLOSE" {
            anyhow::bail!("force-close requests not authorized; no node was started");
        }
        Some(scb)
    } else {
        None
    };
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
        json!({"event":"start", "network":args.ldk_network.to_string(), "backup":backup.is_some(), "node_id":node_id.to_string()}),
    )?;
    let (tx, rx) = mpsc::channel();
    ctrlc::set_handler(move || {
        let _ = tx.send(());
    })
    .context("installing Ctrl-C handler")?;
    if let Some(scb) = backup {
        match recover_backup(args, dir, &mnemonic, scb, overrides, &mut report, &rx) {
            Ok(BackupOutcome::Complete | BackupOutcome::WaitingForOfflinePeer) => {}
            Ok(BackupOutcome::Interrupted) => return Ok(()),
            Err(e) => {
                let _ = record(
                    &mut report,
                    json!({"event":"stage_failed", "stage":"backup"}),
                );
                return Err(e);
            }
        }
    }
    if scanning {
        if let Err(e) = scan_passes(args, &mnemonic, destination.as_ref(), &mut report, &rx) {
            if e.is::<Cancelled>() {
                return Ok(());
            }
            let _ = record(
                &mut report,
                json!({"event":"stage_failed", "stage":"seed_scan"}),
            );
            return Err(e);
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BackupOutcome {
    Complete,
    WaitingForOfflinePeer,
    Interrupted,
}

fn recover_backup(
    args: &Args,
    dir: &Path,
    mnemonic: &Mnemonic,
    scb: scb::StaticChannelBackup,
    peer_address_overrides: HashMap<PublicKey, SocketAddress>,
    report: &mut File,
    rx: &mpsc::Receiver<()>,
) -> Result<BackupOutcome> {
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

    println!("Found {} channel(s) in backup.", scb.channels.len());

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
        println!("Some backup peers were not reached. Contact them to request closure using their latest state.");
    }
    println!("Waiting for channel recovery to complete. This may take a while...");
    println!("You can stop this program by pressing Ctrl-C.");
    println!("To run the recovery again later, see: {}", RERUN_DOCS_URL);
    let mut outcome = BackupOutcome::Interrupted;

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
                outcome = BackupOutcome::Complete;
                println!("Backup recovery finished: LDK reports no pending monitored funds. This does not account for channels missing from the backup.");
                println!(
                    "Your on-chain wallet now holds {} spendable sats.",
                    node.list_balances().spendable_onchain_balance_sats
                );
                break;
            }
            if args.scan_seed && synced && !failed_peers.is_empty() {
                let balances = node.list_balances();
                if only_offline_channels_remain(
                    &balances,
                    node.status().current_best_block.height,
                    &failed_peers,
                ) {
                    println!("Backup recovery is incomplete: only channels awaiting an unreached peer's close remain. Stopping LDK before the phrase scan. For unresolved channels, contact the peer and rerun backup recovery in a fresh folder after closure.");
                    outcome = BackupOutcome::WaitingForOfflinePeer;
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

    info!("stopping node");
    node.stop().context("failed to stop LDK node")?;
    record(
        report,
        json!({"event":"backup_finished", "no_pending_monitored_funds":outcome == BackupOutcome::Complete, "wallet_spendable_sat":node.list_balances().spendable_onchain_balance_sats}),
    )?;
    Ok(outcome)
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

fn cancellable_input(
    rx: &mpsc::Receiver<()>,
    read: impl FnOnce() -> Result<String> + Send + 'static,
) -> Result<String> {
    check_stop(rx)?;
    let (tx, input) = mpsc::channel();
    // stdin cannot be interrupted portably. Only detach a pending read when
    // exiting the CLI; never start another prompt after cancellation.
    thread::spawn(move || {
        let _ = tx.send(read());
    });
    loop {
        check_stop(rx)?;
        match input.recv_timeout(Duration::from_millis(50)) {
            Ok(line) => return line,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

fn sweep_approved(
    txid: bitcoin::Txid,
    approved: Option<bitcoin::Txid>,
    ask: impl FnOnce() -> Result<String>,
) -> Result<bool> {
    if let Some(expected) = approved {
        anyhow::ensure!(
            expected == txid,
            "sweep changed; review the new proposal before approving"
        );
        return Ok(true);
    }
    Ok(ask()? == txid.to_string())
}

fn propose_sweep(
    scan: &seed_scan::Scan,
    dest: &bitcoin::Address,
    rate: u64,
    approval: Option<bitcoin::Txid>,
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
        json!({"event":"sweep_proposed", "pass":pass, "txid":txid.to_string(), "destination":dest.to_string(), "net_sat":net, "fee_sat":plan.fee_sat, "inputs":plan.tx.input.iter().map(|i|i.previous_output.to_string()).collect::<Vec<_>>()}),
    )?;
    let approved = sweep_approved(txid, approval, || {
        if io::stdin().is_terminal() {
            cancellable_input(rx, || {
                prompt("Check the destination and fee. Type the full txid to broadcast, or press Enter to leave it unspent:")
            })
        } else {
            Ok(String::new())
        }
    })?;
    check_stop(rx)?;
    if approved {
        let sent = scan.broadcast(&plan, || {
            check_stop(rx)?;
            // Preserve the intended txid even if the server accepts the transaction but its reply is lost.
            record(
                report,
                json!({"event":"broadcast_attempt", "txid":txid.to_string()}),
            )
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
    } else {
        println!("Sweep not broadcast.");
    }
    Ok(())
}

/// Scan only after the SCB node has stopped, never alongside its monitor sweeper.
fn scan_passes(
    args: &Args,
    mnemonic: &Mnemonic,
    destination: Option<&bitcoin::Address>,
    report: &mut File,
    rx: &mpsc::Receiver<()>,
) -> Result<()> {
    println!("Seed scan cannot find open channels or make unknown peers close. Ask each missing peer or LSP to force-close using their latest state, then scan again after confirmation.");
    println!("The configured Esplora server can associate all queried addresses with this recovery. Prefer your own server.");
    let mut pass = 0u64;
    loop {
        if rx.try_recv().is_ok() {
            break;
        }
        pass += 1;
        println!(
            "Seed scan pass {pass}: indices {} through {} ...",
            args.scan_start,
            args.scan_start + args.scan_count - 1
        );
        record(
            report,
            json!({"event":"scan_started", "pass":pass, "start":args.scan_start, "count":args.scan_count}),
        )?;
        let scan = seed_scan::discover(
            mnemonic,
            args.ldk_network,
            &args.esplora_server,
            args.scan_start,
            args.scan_count,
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
        if let (Some(dest), Some(rate)) = (destination, args.fee_rate) {
            if scan.outputs().iter().any(|o| o.confirmed) {
                match propose_sweep(&scan, dest, rate, args.approve_sweep, pass, report, rx) {
                    Err(e) if args.scan_interval.is_some() && e.is::<seed_scan::StaleInput>() => {
                        eprintln!("{e}")
                    }
                    result => result?,
                }
            }
        }
        match args.scan_interval {
            Some(seconds) => {
                println!("Next pass in {seconds} seconds; Ctrl-C to stop.");
                if rx.recv_timeout(Duration::from_secs(seconds))
                    != Err(mpsc::RecvTimeoutError::Timeout)
                {
                    break;
                }
            }
            None => break,
        }
    }
    Ok(())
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
    #[test]
    fn blocked_approval_is_cancelled_without_input() {
        let (stop, rx) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let err = cancellable_input(&rx, move || {
            stop.send(()).unwrap();
            // Fail rather than hang if the cancellation path regresses.
            let _ = blocked.recv_timeout(Duration::from_secs(3));
            Ok("not approved".into())
        })
        .unwrap_err();
        assert!(err.is::<Cancelled>());
        release.send(()).unwrap();
    }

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
    fn sweep_requires_exact_proposal() {
        use bitcoin::hashes::Hash;
        let txid = bitcoin::Txid::from_byte_array([1; 32]);
        let other = bitcoin::Txid::from_byte_array([2; 32]);
        assert!(sweep_approved(txid, Some(other), || panic!("must not reprompt")).is_err());
        assert!(sweep_approved(txid, Some(txid), || panic!("unexpected prompt")).unwrap());
        for input in ["", "yes", "FORCE CLOSE", &other.to_string()] {
            assert!(!sweep_approved(txid, None, || Ok(input.into())).unwrap());
        }
        assert!(sweep_approved(txid, None, || Ok(txid.to_string())).unwrap());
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
}
