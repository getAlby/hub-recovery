//! Exercise the seed-only workflow after a peer has reported a channel ID.
//! All chain responses and sweep submissions stay inside this loopback mock.
use super::*;
use bitcoin::{
    absolute, blockdata::constants::genesis_block, consensus, hashes::Hash, transaction, Address,
    Amount, Network, OutPoint, ScriptBuf, Transaction, TxIn, TxOut, WScriptHash,
};
use clap::Parser;
use std::{
    fs::{self, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    sync::atomic::{AtomicUsize, Ordering},
};

#[derive(Clone, Copy)]
enum Close {
    Pending,
    Confirmed,
    LookupFailed,
}

fn payout(script_pubkey: ScriptBuf) -> Transaction {
    Transaction {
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
    }
}

fn check_recovery(close: Close) {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!(
        "hubrec-payouts-{}-{}.jsonl",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
    ));
    let mut report = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let args = Args::parse_from([
        "hub-recovery",
        "-n",
        "regtest",
        "--esplora-server",
        &endpoint,
    ]);
    let mnemonic = Mnemonic::from_entropy(&[42; 16]).unwrap();
    let funding = payout(ScriptBuf::new_p2wsh(&WScriptHash::from_byte_array([1; 32])));
    let channel_id = hex::encode(funding.compute_txid().to_byte_array());
    let funding_id = funding.compute_txid().to_string();
    let (stop, rx) = mpsc::channel();
    let (done, done_rx) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut addresses: Vec<String> = Vec::new();
        let mut sweeps = Vec::new();
        let mut closed = false;
        let mut ready_before_wait = None;
        let mut outputs = Vec::new();
        loop {
            let mut conn = match listener.accept() {
                Ok((conn, _)) => conn,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if !matches!(
                        done_rx.recv_timeout(Duration::from_millis(1)),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    ) {
                        break;
                    }
                    continue;
                }
                Err(e) => panic!("{e}"),
            };
            conn.set_nonblocking(false).unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut reader = BufReader::new(&conn);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut request = line.split_whitespace();
            let method = request.next().unwrap();
            let path = request.next().unwrap();
            let parts: Vec<_> = path.trim_start_matches('/').split('/').collect();
            let mut length = 0;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if header.trim().is_empty() {
                    break;
                }
                if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut status = "200 OK";
            let body = match parts.as_slice() {
                ["block-height", "0"] => genesis_block(Network::Regtest)
                    .block_hash()
                    .to_string()
                    .into_bytes(),
                ["address", address, "utxo"] => {
                    if addresses.len() < 2 && !addresses.iter().any(|a| a == *address) {
                        addresses.push(address.to_string());
                        let script = address
                            .parse::<Address<_>>()
                            .unwrap()
                            .require_network(Network::Regtest)
                            .unwrap()
                            .script_pubkey();
                        outputs.push(payout(script));
                    }
                    match addresses.iter().position(|a| a == *address) {
                        Some(i) if i == 0 || closed => {
                            // Keep returning the first outpoint after submission to simulate a lagging index.
                            serde_json::to_vec(&json!([{"txid":outputs[i].compute_txid(),"vout":0,"value":50000,"status":{"confirmed":true}}])).unwrap()
                        }
                        _ => b"[]".to_vec(),
                    }
                }
                ["tx", id, "raw"] if *id == funding_id => {
                    ready_before_wait = Some(!sweeps.is_empty());
                    if matches!(close, Close::LookupFailed) {
                        status = "400 Bad Request";
                        Vec::new()
                    } else {
                        consensus::serialize(&funding)
                    }
                }
                ["tx", id, "raw"] => consensus::serialize(
                    outputs
                        .iter()
                        .find(|tx| tx.compute_txid().to_string() == *id)
                        .unwrap(),
                ),
                ["tx", id, "outspend", "0"] if *id == funding_id => {
                    closed = matches!(close, Close::Confirmed);
                    if closed {
                        serde_json::to_vec(&json!({"spent":true,"txid":outputs.get(1).map(Transaction::compute_txid).unwrap_or_else(|| funding.compute_txid()),"status":{"confirmed":true}})).unwrap()
                    } else {
                        stop.send(()).unwrap();
                        br#"{"spent":false}"#.to_vec()
                    }
                }
                ["tx", _, "outspend", "0"] => br#"{"spent":false}"#.to_vec(),
                ["tx", _, "status"] => br#"{"confirmed":true}"#.to_vec(),
                ["fee-estimates"] => br#"{"6":1}"#.to_vec(),
                ["tx"] if method == "POST" => {
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).unwrap();
                    let tx: Transaction =
                        consensus::deserialize(&hex::decode(body).unwrap()).unwrap();
                    sweeps.push(
                        tx.input
                            .iter()
                            .map(|i| i.previous_output)
                            .collect::<Vec<_>>(),
                    );
                    tx.compute_txid().to_string().into_bytes()
                }
                _ => panic!("unexpected endpoint {path}"),
            };
            write!(
                conn,
                "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .unwrap();
            conn.write_all(&body).unwrap();
        }
        (ready_before_wait, sweeps, outputs)
    });

    let result = recover_payouts(&args, &mnemonic, true, &[channel_id], &mut report, &rx);
    let _ = done.send(());
    let (ready_before_wait, sweeps, outputs) = server.join().unwrap();
    drop(report);
    let report = fs::read_to_string(&path).unwrap();
    fs::remove_file(path).unwrap();

    assert_eq!(
        ready_before_wait,
        Some(true),
        "ready payout must be swept before looking up the requested close"
    );
    let expected_passes = if matches!(close, Close::Confirmed) {
        2
    } else {
        1
    };
    assert_eq!(report.matches("scan_started").count(), expected_passes);
    let expected_sweeps: Vec<_> = outputs[..expected_passes]
        .iter()
        .map(|tx| vec![OutPoint::new(tx.compute_txid(), 0)])
        .collect();
    assert_eq!(sweeps, expected_sweeps);
    if matches!(close, Close::Pending) {
        assert!(result.unwrap_err().is::<Cancelled>());
    } else {
        result.unwrap();
    }
    if matches!(close, Close::LookupFailed) {
        assert!(report.contains("close_watch_failed"));
    }
}

#[test]
fn ready_payout_is_swept_before_a_pending_close() {
    check_recovery(Close::Pending);
}

#[test]
fn confirmed_close_triggers_a_rescan_without_resweeping_the_first_payout() {
    check_recovery(Close::Confirmed);
}

#[test]
fn funding_lookup_failure_does_not_prevent_sweeping() {
    check_recovery(Close::LookupFailed);
}
