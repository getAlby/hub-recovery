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
