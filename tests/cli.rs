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
    fn backup(&self) {
        fs::write(self.0.join("scb"), serde_json::json!({"node_id":NODE,"channels":[{"channel_id":"test-channel","peer_id":NODE,"funding_tx_id":"test-funding","peer_socket_address":"127.0.0.1:1"}],"monitors":[{"key":"test","value":"00"}]}).to_string()).unwrap();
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
    let args = [
        "--scan-count",
        "1",
        "--esplora-server",
        "http://127.0.0.1:0",
    ];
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
fn confirmation_precedes_node_and_report_creation() {
    let folder = Folder::new();
    folder.backup();
    let result = folder.run(&["-b", "scb", "--scan-seed"]);
    assert!(!result.status.success());
    let text = String::from_utf8(result.stdout).unwrap();
    assert!(
        text.contains(NODE) && text.contains("test-channel") && text.contains("Type FORCE CLOSE")
    );
    assert!(!folder.0.join("ldk_data").exists());
    assert!(!folder.0.join("hub-recovery-report.jsonl").exists());
}
#[test]
fn invalid_backup_no_fallback_and_seed_only_rejects_peer_flags() {
    let folder = Folder::new();
    let result = folder.run(&["-b", "missing", "--scan-seed"]);
    assert!(!result.status.success());
    assert!(String::from_utf8(result.stderr)
        .unwrap()
        .contains("not falling back"));
    for flag in ["--confirm-force-close", "--scan-seed"] {
        assert!(!folder.run(&["--seed-only", flag]).status.success());
    }
    assert!(!folder
        .run(&[
            "--seed-only",
            "--peer-address",
            &format!("{NODE}@127.0.0.1:9735")
        ])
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
            "--scan-count",
            "5",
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
fn interval_discards_stale_inputs_and_proposes_only_remaining_funds() {
    use bitcoin::{
        absolute, consensus, transaction, Address, Amount, Network, OutPoint, Transaction, TxIn,
        TxOut,
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut pass = 0;
        let mut funding = std::collections::HashMap::new();
        for conn in listener.incoming() {
            let mut conn = conn.unwrap();
            let mut request = String::new();
            BufReader::new(&conn).read_line(&mut request).unwrap();
            assert!(request.starts_with("GET "), "unexpected broadcast");
            let path: Vec<_> = request
                .split_whitespace()
                .nth(1)
                .unwrap()
                .trim_start_matches('/')
                .split('/')
                .collect();
            let mut status = "200 OK";
            let body = match path.as_slice() {
                ["block-height", "0"] => {
                    pass += 1;
                    if pass == 3 {
                        status = "503 Unavailable";
                    }
                    bitcoin::blockdata::constants::genesis_block(Network::Bitcoin)
                        .block_hash()
                        .to_string()
                        .into_bytes()
                }
                ["address", address, "utxo"] => {
                    let script = address
                        .parse::<Address<_>>()
                        .unwrap()
                        .require_network(Network::Bitcoin)
                        .unwrap()
                        .script_pubkey();
                    if pass == 2 && script.is_p2wsh() {
                        b"[]".to_vec()
                    } else {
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
                                script_pubkey: script,
                            }],
                        };
                        let id = tx.compute_txid().to_string();
                        funding.insert(id.clone(), tx);
                        serde_json::to_vec(&serde_json::json!([{"txid":id,"vout":0,"value":50000,"status":{"confirmed":true}}])).unwrap()
                    }
                }
                ["tx", id, "raw"] => consensus::serialize(&funding[*id]),
                ["tx", _, "status"] => br#"{"confirmed":true}"#.to_vec(),
                ["tx", id, "outspend", "0"] => serde_json::to_vec(
                    &serde_json::json!({"spent":funding[*id].output[0].script_pubkey.is_p2wsh()}),
                )
                .unwrap(),
                _ => panic!("unexpected path: {path:?}"),
            };
            write!(
                conn,
                "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .unwrap();
            conn.write_all(&body).unwrap();
            if pass == 3 {
                break;
            }
        }
    });
    let folder = Folder::new();
    let result = folder.run(&[
        "--seed-only",
        "--scan-count",
        "1",
        "--scan-interval",
        "1",
        "--esplora-server",
        &endpoint,
        "--sweep-to",
        "1A1zP1eP5QGefi2DMPTfTL5SLmv7DivfNa",
        "--fee-rate",
        "2",
    ]);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        !result.status.success() && stderr.contains("503"),
        "{stderr}"
    );
    server.join().unwrap();
    let report = fs::read_to_string(folder.0.join("hub-recovery-report.jsonl")).unwrap();
    let proposals: Vec<serde_json::Value> = report
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .filter(|r: &serde_json::Value| r["event"] == "sweep_proposed")
        .collect();
    assert_eq!(proposals.len(), 1);
    assert_eq!(proposals[0]["pass"], 2);
    assert_eq!(proposals[0]["inputs"].as_array().unwrap().len(), 1);
    assert!(!report.contains("broadcast_attempt"));
}

#[test]
fn repeated_seed_scan_queries_only_esplora_and_preserves_partial_report() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    // Fail the next pass explicitly: this must yield an error, not an empty successful scan.
    let server = thread::spawn(move || {
        let mut paths = Vec::new();
        for (i, conn) in listener.incoming().take(4).enumerate() {
            let mut conn = conn.unwrap();
            let mut request = String::new();
            BufReader::new(&conn).read_line(&mut request).unwrap();
            let body = if i == 0 {
                "000000000019d6689c085ae165831e934ff763ae46a2a6c172b3f1b60a8ce26f"
            } else {
                "[]"
            };
            let status = if i == 3 { "503 Unavailable" } else { "200 OK" };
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
    let result = folder.run(&[
        "--seed-only",
        "--scan-count",
        "1",
        "--scan-interval",
        "1",
        "--esplora-server",
        &endpoint,
    ]);
    assert!(!result.status.success());
    assert!(String::from_utf8(result.stderr).unwrap().contains("503"));
    let paths = server.join().unwrap();
    assert!(paths[0].starts_with("GET /block-height/0 ") && paths[3] == paths[0]);
    assert!(paths[1..3]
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
        2
    );
    assert_eq!(
        rows.iter()
            .filter(|r| r["event"] == "scan_finished")
            .count(),
        1
    );
    assert!(!folder.run(&["--seed-only"]).status.success());
    assert_eq!(fs::read_to_string(path).unwrap(), text);
}
