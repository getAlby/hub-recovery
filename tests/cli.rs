//! The subprocess uses a published test mnemonic, fresh data, and loopback HTTP only.
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::PathBuf,
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
};

static SEQ: AtomicUsize = AtomicUsize::new(0);
const WORDS: &str = "limit reward expect search tissue call visa fit thank cream brave jump";
const NODE: &str = "037e702144c4fa485d42f0f69864e943605823763866cf4bf619d2d2cf2eda420b";
struct Folder(PathBuf);
impl Folder {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!(
            "hubrec-cli-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir(&p).unwrap();
        Self(p)
    }
    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_hub-recovery"))
            .current_dir(&self.0)
            .args(["--use-workdir", "-s", WORDS])
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
    fn input(&self, args: &[&str], input: &[u8]) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_hub-recovery"))
            .current_dir(&self.0)
            .args(["--use-workdir", "-s", WORDS])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        child.wait_with_output().unwrap()
    }
}
impl Drop for Folder {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn missing_backup_requires_separate_phrase_scan_consent() {
    let folder = Folder::new();
    let args = ["--esplora-server", "http://127.0.0.1:0"];
    for input in [b"\n\n".as_slice(), b"\nFORCE CLOSE\n"] {
        let result = folder.input(&args, input);
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("phrase-only scan not authorized"));
        assert!(!folder.0.join("hub-recovery-report.jsonl").exists());
    }
    let result = folder.input(&args, b"\nSCAN\n");
    assert!(!result.status.success()); // Deliberately unavailable loopback endpoint.
    let report = fs::read_to_string(folder.0.join("hub-recovery-report.jsonl")).unwrap();
    assert!(report.contains("scan_started") && !report.contains("peer_contact"));
    assert!(!folder.0.join("ldk_data").exists());
}
#[test]
fn missing_backup_prompts_for_peers_and_scans_without_them() {
    let folder = Folder::new();
    let args = ["--esplora-server", "http://127.0.0.1:0"];
    // An invalid peer line is asked again; the empty line then starts the scan without peers.
    let result = folder.input(&args, b"\nSCAN\n127.0.0.1:9735\n\n");
    assert!(!result.status.success()); // Deliberately unavailable loopback endpoint.
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(stdout.contains("<node_id>@<host>:<port>") && stdout.contains("Try again"));
    let report = fs::read_to_string(folder.0.join("hub-recovery-report.jsonl")).unwrap();
    assert!(report.contains("scan_started") && !report.contains("peer_contact"));
    assert!(!folder.0.join("ldk_data").exists());
}
#[test]
fn seed_only_with_peers_starts_peer_closures_before_scanning() {
    let folder = Folder::new();
    let result = folder.run(&[
        "--seed-only",
        "--esplora-server",
        "http://127.0.0.1:0",
        "--peer-address",
        &format!("{NODE}@127.0.0.1:1"),
    ]);
    // The node cannot start without Esplora, so no peer is contacted and nothing is scanned.
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("failed to start LDK node"));
    let report = fs::read_to_string(folder.0.join("hub-recovery-report.jsonl")).unwrap();
    assert!(report.contains("\"stage\":\"peer_closures\""));
    assert!(!report.contains("peer_contact") && !report.contains("scan_started"));
}
#[cfg(unix)]
#[test]
fn broken_default_backup_is_not_an_absent_backup() {
    let folder = Folder::new();
    std::os::unix::fs::symlink("missing", folder.0.join("channel-backup.json")).unwrap();
    let result = folder.input(&[], b"\nSCAN\n");
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("not falling back"));
    assert!(!folder.0.join("hub-recovery-report.jsonl").exists());
}
#[test]
fn only_seed_only_is_added_to_original_help() {
    let folder = Folder::new();
    let help = folder.run(&["--help"]);
    let help = String::from_utf8(help.stdout).unwrap();
    let flags: std::collections::BTreeSet<_> = help
        .split_whitespace()
        .filter(|w| w.starts_with("--"))
        .collect();
    assert_eq!(
        flags,
        [
            "--seed",
            "--backup-file",
            "--seed-only",
            "--ldk-network",
            "--esplora-server",
            "--peer-address",
            "--withdraw-address",
            "--use-workdir",
            "--help"
        ]
        .into_iter()
        .collect()
    );
}
#[test]
fn bad_withdraw_address_stops_before_anything_is_contacted() {
    let folder = Folder::new();
    // Malformed, and a testnet address on mainnet.
    for address in [
        "not-an-address",
        "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx",
    ] {
        let result = folder.run(&["--seed-only", "--withdraw-address", address]);
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("invalid --withdraw-address"));
        assert!(!folder.0.join("hub-recovery-report.jsonl").exists());
    }
}
#[test]
fn withdraw_address_prompt_repeats_until_valid_or_empty() {
    let folder = Folder::new();
    let args = ["--seed-only", "--esplora-server", "http://127.0.0.1:0"];
    let result = folder.input(
        &args,
        b"nonsense\nbc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4\n",
    );
    assert!(!result.status.success()); // Deliberately unavailable loopback endpoint.
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(stdout.contains("Try again"));
    assert!(stdout
        .contains("Recovered funds will be sent to bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4."));
    let report = fs::read_to_string(folder.0.join("hub-recovery-report.jsonl")).unwrap();
    assert!(report.contains("\"withdraw_address\":\"bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4\""));
}
#[test]
fn invalid_backup_no_fallback_and_seed_only_rejects_peer_flags() {
    let folder = Folder::new();
    let result = folder.run(&["-b", "missing"]);
    assert!(!result.status.success());
    assert!(String::from_utf8(result.stderr)
        .unwrap()
        .contains("not falling back"));
    for flag in ["--confirm-force-close", "--scan-seed"] {
        assert!(!folder.run(&["--seed-only", flag]).status.success());
    }
    assert!(!folder
        .run(&["--seed-only", "--peer-address", "127.0.0.1:9735"])
        .status
        .success());
    assert!(!folder
        .run(&["--seed-only", "-b", "missing"])
        .status
        .success());
    assert!(!folder
        .run(&["--seed-only", "--scan-start", "999", "--scan-count", "2"])
        .status
        .success());
    assert!(!folder.0.join("hub-recovery-report.jsonl").exists());
}
#[cfg(unix)]
#[test]
fn ctrl_c_during_discovery_does_not_publish_a_partial_pass() {
    let folder = Folder::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let child = Command::new(env!("CARGO_BIN_EXE_hub-recovery"))
        .current_dir(&folder.0)
        .args([
            "--use-workdir",
            "-s",
            WORDS,
            "--seed-only",
            "--esplora-server",
            &endpoint,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let server = thread::spawn(move || {
        for (i, conn) in listener.incoming().take(2).enumerate() {
            let mut conn = conn.unwrap();
            let mut line = String::new();
            BufReader::new(&conn).read_line(&mut line).unwrap();
            let body = if i == 0 {
                assert!(line.starts_with("GET /block-height/0 "));
                "000000000019d6689c085ae165831e934ff763ae46a2a6c172b3f1b60a8ce26f"
            } else {
                assert!(line.starts_with("GET /address/"));
                assert!(Command::new("kill")
                    .args(["-INT", &pid.to_string()])
                    .status()
                    .unwrap()
                    .success());
                thread::sleep(std::time::Duration::from_millis(100));
                "[]"
            };
            write!(
                conn,
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    let result = child.wait_with_output().unwrap();
    server.join().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let report = fs::read_to_string(folder.0.join("hub-recovery-report.jsonl")).unwrap();
    assert!(report.contains("scan_started"));
    for event in [
        "seed_output",
        "scan_finished",
        "stage_failed",
        "broadcast_attempt",
    ] {
        assert!(!report.contains(event));
    }
}

#[test]
fn failed_seed_scan_queries_only_esplora_and_preserves_partial_report() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    // Fail partway through discovery: this must yield an error, not an empty successful scan.
    // A rate limit is retried first; the permanent error after it is not.
    let server = thread::spawn(move || {
        let mut paths = Vec::new();
        for (i, conn) in listener.incoming().take(5).enumerate() {
            let mut conn = conn.unwrap();
            let mut request = String::new();
            BufReader::new(&conn).read_line(&mut request).unwrap();
            let body = if i == 0 {
                "000000000019d6689c085ae165831e934ff763ae46a2a6c172b3f1b60a8ce26f"
            } else {
                "[]"
            };
            let status = match i {
                3 => "429 Too Many Requests\r\nRetry-After: 0",
                4 => "400 Bad Request",
                _ => "200 OK",
            };
            write!(
                conn,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            paths.push(request);
        }
        paths
    });
    let folder = Folder::new();
    let result = folder.run(&["--seed-only", "--esplora-server", &endpoint]);
    assert!(!result.status.success());
    assert!(String::from_utf8(result.stderr).unwrap().contains("400"));
    assert!(String::from_utf8_lossy(&result.stdout).contains("Retrying in 0 seconds"));
    let paths = server.join().unwrap();
    assert!(paths[0].starts_with("GET /block-height/0 "));
    // The rate-limited request is sent again unchanged.
    assert_eq!(paths[3], paths[4]);
    assert!(paths[1..]
        .iter()
        .all(|path| path.starts_with("GET /address/") && path.contains("/utxo ")));
    assert!(!folder.0.join("ldk_data").exists());
    let path = folder.0.join("hub-recovery-report.jsonl");
    let text = fs::read_to_string(&path).unwrap();
    assert!(!text.contains(WORDS));
    let rows: Vec<serde_json::Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(
        rows.iter().filter(|r| r["event"] == "scan_started").count(),
        1
    );
    assert_eq!(
        rows.iter()
            .filter(|r| r["event"] == "scan_finished")
            .count(),
        0
    );
    assert!(!folder.run(&["--seed-only"]).status.success());
    assert_eq!(fs::read_to_string(path).unwrap(), text);
}

// All HTTP interactions use a disposable loopback fixture; verify the bytes sent
// by the CLI without borrowing its fee or wallet-derivation implementation.
#[test]
fn full_scan_sweeps_ready_then_waiting_payouts_to_first_hub_receive_address() {
    full_scan_sweeps_ready_then_waiting_payouts(None);
}
#[test]
fn full_scan_sweeps_ready_then_waiting_payouts_to_withdraw_address() {
    full_scan_sweeps_ready_then_waiting_payouts(Some("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4"));
}
/// Without `withdraw`, the payouts must go to the first Hub receive address.
fn full_scan_sweeps_ready_then_waiting_payouts(withdraw: Option<&str>) {
    use bitcoin::{
        absolute, consensus, transaction, Address, Amount, Network, OutPoint, Transaction, TxIn,
        TxOut,
    };
    use std::{collections::HashSet, io::Read};
    let folder = Folder::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let words = format!("{}about", "abandon ".repeat(11)); // BIP84 test vector.
    let destination = withdraw
        .unwrap_or("bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu")
        .to_string();
    let expected_destination = destination.clone();
    let server = thread::spawn(move || {
        let mut queries = HashSet::new();
        let mut funding = Vec::<Transaction>::new();
        let mut sweeps = Vec::<String>::new();
        let mut sweeps_checked = HashSet::new();
        for conn in listener.incoming() {
            let mut conn = conn.unwrap();
            let mut reader = BufReader::new(&conn);
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            let mut content_len = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                if let Some(len) = line.to_lowercase().strip_prefix("content-length:") {
                    content_len = len.trim().parse().unwrap();
                }
            }
            let path: Vec<_> = request
                .split_whitespace()
                .nth(1)
                .unwrap()
                .trim_start_matches('/')
                .split('/')
                .collect();
            let post = request.starts_with("POST ");
            let body = match path.as_slice() {
                ["block-height", "0"] => {
                    bitcoin::blockdata::constants::genesis_block(Network::Bitcoin)
                        .block_hash()
                        .to_string()
                        .into_bytes()
                }
                ["address", address, "utxo"] => {
                    assert!(queries.insert(address.to_string()));
                    if queries.len() <= 2 {
                        let script_pubkey = address
                            .parse::<Address<_>>()
                            .unwrap()
                            .require_network(Network::Bitcoin)
                            .unwrap()
                            .script_pubkey();
                        let tx = Transaction {
                            version: transaction::Version::TWO,
                            lock_time: absolute::LockTime::ZERO,
                            input: vec![TxIn {
                                previous_output: OutPoint {
                                    vout: 0,
                                    ..OutPoint::null()
                                },
                                ..Default::default()
                            }],
                            output: vec![TxOut {
                                value: Amount::from_sat(50_000),
                                script_pubkey,
                            }],
                        };
                        let txid = tx.compute_txid();
                        funding.push(tx);
                        serde_json::to_vec(&serde_json::json!([{"txid":txid.to_string(), "vout":0,"value":50000,"status":{"confirmed":funding.len()==1}}])).unwrap()
                    } else {
                        b"[]".to_vec()
                    }
                }
                ["tx", id, "raw"] => consensus::serialize(
                    funding
                        .iter()
                        .find(|f| f.compute_txid().to_string() == *id)
                        .unwrap(),
                ),
                ["fee-estimates"] => {
                    assert_eq!(queries.len(), 2000);
                    br#"{"6":1.8}"#.to_vec()
                }
                // The second payout's closing transaction and both sweeps
                // confirm as soon as the tool asks about them.
                ["tx", id, "status"] => {
                    if sweeps.contains(&id.to_string()) {
                        sweeps_checked.insert(id.to_string());
                    } else {
                        assert!(funding.iter().any(|f| f.compute_txid().to_string() == *id));
                    }
                    br#"{"confirmed":true}"#.to_vec()
                }
                ["tx", _, "outspend", "0"] => br#"{"spent":false}"#.to_vec(),
                ["tx"] if post => {
                    let mut raw = vec![0; content_len];
                    reader.read_exact(&mut raw).unwrap();
                    let tx: Transaction =
                        consensus::deserialize(&hex::decode(raw).unwrap()).unwrap();
                    // The payout that was ready is swept first, the one that
                    // had to wait for its closing transaction second.
                    assert_eq!(tx.input.len(), 1);
                    assert_eq!(
                        tx.input[0].previous_output,
                        OutPoint::new(funding[sweeps.len()].compute_txid(), 0)
                    );
                    sweeps.push(tx.compute_txid().to_string());
                    assert_eq!(tx.output.len(), 1);
                    assert_eq!(
                        Address::from_script(&tx.output[0].script_pubkey, Network::Bitcoin)
                            .unwrap()
                            .to_string(),
                        expected_destination
                    );
                    let fee = 50_000 - tx.output[0].value.to_sat();
                    assert!((2 * tx.vsize() as u64..=2 * tx.vsize() as u64 + 4).contains(&fee));
                    tx.compute_txid().to_string().into_bytes()
                }
                _ => panic!("unexpected endpoint {path:?}"),
            };
            write!(
                conn,
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .unwrap();
            conn.write_all(&body).unwrap();
            if sweeps.len() == 2 && sweeps_checked.len() == 2 {
                return;
            }
        }
    });
    let result = Command::new(env!("CARGO_BIN_EXE_hub-recovery"))
        .current_dir(&folder.0)
        .args([
            "--use-workdir",
            "--seed-only",
            "-s",
            &words,
            "--esplora-server",
            &endpoint,
        ])
        .args(withdraw.iter().flat_map(|a| ["--withdraw-address", a]))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let report = fs::read_to_string(folder.0.join("hub-recovery-report.jsonl")).unwrap();
    assert!(report.contains("broadcast_submitted") && report.contains("\"fee_rate_sat_vb\":2"));
    assert_eq!(report.matches("broadcast_submitted").count(), 2);
    assert_eq!(
        report
            .matches(&format!("\"destination\":\"{destination}\""))
            .count(),
        2
    );
    let stdout = String::from_utf8_lossy(&result.stdout);
    let destination_line = match withdraw {
        Some(address) => format!("Recovered funds will be sent to {address}."),
        None => {
            "Recovered funds will stay in the on-chain wallet of your recovery phrase.".to_string()
        }
    };
    for line in [
        destination_line.as_str(),
        "Found 2 payout(s) to recover:",
        "50000 sats: ready to sweep",
        "50000 sats: channel was closed, waiting to become spendable",
        "50000 sats: now spendable",
        "Recovery completed successfully.",
    ] {
        assert!(stdout.contains(line), "missing {line:?} in:\n{stdout}");
    }
    assert!(!report.contains(&words));
    // With a withdrawal address, the on-chain wallet is checked for other
    // funds after the sweeps. The fixture is gone by then, so that check fails;
    // it must be reported without failing the recovery.
    assert_eq!(
        stdout.contains("Could not check the on-chain wallet of your recovery phrase"),
        withdraw.is_some(),
        "{stdout}"
    );
    assert_eq!(
        report.contains("wallet_withdrawal_failed"),
        withdraw.is_some()
    );
    assert_eq!(folder.0.join("ldk_data").exists(), withdraw.is_some());
    server.join().unwrap();
}
