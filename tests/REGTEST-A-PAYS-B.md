# Exact A-opens, A-pays-B, B-deleted regtest

This **additional** December 2, 2026 run is distinct from the earlier reverse-direction 30,000-sat experiment in `REGTEST.md`. Both Hubs were genuine v1.21.2 binaries, with local Bitcoin Core 28.1 and local electrs. No remote wallets, peers or services were used for the test.

## Reproduction

Follow `REGTEST.md`'s tool paths, private directory, loopback isolation and port-offset setup. For the new scenario set `REGTEST_A_PAYS_B=1` before `python3 tests/regtest_hubs.py`. Only A gets miner funds. A opens a 90,000-sat channel, pays B's 50,000-sat invoice, opens a 600,000-sat channel, and pays B's second 50,000-sat invoice. The smaller first channel cannot carry both payments. The harness waits for B's SCB to contain both funding transactions and two monitors, then saves that snapshot **after the first payment and before the second**. The first historical run reported below predated this check: its exported SCB covered only the channel that remained open. Stop B and recursively delete its DB, WAL, LDK state, and all other contents of the original `private/B`; no directory is archived. This is a fixture-only deletion guarded by fresh root creation, ownership, private permissions, no symlinks, and expected Hub database and LDK paths. The separately exported recovery phrase and SCB remain available to exercise their respective modes.

With one funding outpoint spent by A and the other still unspent, start electrs as in `REGTEST.md`. First run `python3 tests/regtest_wrong_phrase.py`, then `python3 tests/regtest_seed_sweep.py`, then the SCB recovery command, mine blocks and run `regtest_restore.py`. In a **separate fresh fixture**, use both `REGTEST_A_PAYS_B=1` and `REGTEST_MANUAL_RECONNECT=1` to exercise phrase restoration/manual reconnect instead of SCB. After the fixture stops both Hubs, restart just Core/electrs and run `regtest_seed_sweep.py` to verify the two-input sweep.

## Confirmed mixed-state results

A settled both 50,000-sat invoices. Payment hashes: `1f08bc2be9d8acc50b92975c4f7c4640c309aa0bd19d2d94b6cc775dc883d1f1` and `f0f6aedd86d8fb60457e8275b288368780bb34b8bef0ed408d6219d5a8e31217`. Both peer commitments had a **50,000-sat** output for B. After B's original directory was deleted:

| B's recovery path | Confirmed payout outpoint | Confirmed sweep (net; fee) |
|---|---|---|
| Phrase only, no SCB; A previously closed this channel | `be273096453e4d3c181163b66203a0315eac5b1e23f9a6edd9d5dd2e907cfbd4:2`, index 736 | `81a84f1ac478537ab3c7dbd55d9c803b66ee6834c179fe496a1e250ae76baa5c`, height 123: **49,778 sats** to the explicit destination; 222 fee |
| SCB; the other channel remained open until recovery contacted A | `a21e707bfcd85d349231a89e1047ac65b7c3fe3f98c194429a69a839b0c09f14:3` | `765cca9b2dd9ea939cce52e03628276791b558433de201b1333b86fed9858572`, height 137: **49,889 sats** to B's on-chain wallet; 111 fee |

Both sweep txs were traced from the funding outpoints through the commitment outputs. Net recovered: **99,667 of 100,000 sats**. The first destination was the designated local test wallet, not B's on-chain wallet. SCB recovery exited normally. A pristine B imported only the phrase and reported its original node ID, zero channels and **49,889 sats** spendable. The recovery log had one bogus ChannelReestablish line and neither stale-holder broadcast warning listed in `AGENTS.md`.

**Wrong phrase:** on the same live chain, a valid, unrelated BIP39 mnemonic supplied with B's SCB exited 1 before creating a recovery report. With no SCB, the same mnemonic scanned all indices 0–999 and found zero outputs. Both controls left the mempool unchanged and the open funding outpoint unspent. An empty scan by itself is **not** an authentication check.

**Manual reconnect, independent exact fixture:** Both original channels were funded by A, and each resulted in a 50,000-sat payout for B. After actual deletion, a fresh B restored from its phrase had zero channels. The remaining funding outpoint was unspent before B's `POST /api/peers` for A. The request succeeded; the funding outpoint was spent by `b026176c513080e7056776eeb6ba9e7322bde23385b2cbc21a974b53709fab15` and the restored channel list remained empty. The brief connected state was **not** captured by peer-list polling on this run. After both Hubs stopped, the phrase-only scanner found confirmed B payouts at indices 319 and 838. Sweep `5bf92252f0c5aef500115589cb9f1fff8aad048c4415c4f0b647cf40d85aba46` spent both: **99,640 sats**, 360 fee, verified in Core with two confirmations. This tests this Hub/LDK pair and regtest only, not reconnect behavior of arbitrary peers.

## Review rerun with a verified two-channel SCB

Two fresh fixtures used the same updated debug binary (`sha256:21f0b7d2a2951c150a55b972479e19844aa268979c99f1bb5fd077cd069e9b34`). Both confirmed a 49,778-sat phrase-only sweep before SCB recovery. On the first, the wrong phrase was rejected without creating `ldk_data` or a report, and the unrelated seed scan found zero outputs across 1,000 indices. The subsequent SCB process contacted the peer but exited 101 during wallet sync, without `backup_finished`. Its stderr was not retained; the cause remains unverified. The run did **not** establish SCB sweep or restore success.

On the second fixture, Core confirmed phrase sweep `6620a3ac1c1a3896eca18115cfe149f06cd0f3453bf02a587fcb9d9c34cad47d`. SCB recovery exited 0; Core traced the other funding outpoint through commitment `f68126e70d0b7eea10018f263b29e533a804dfa9fe66bea0a084ff57e613e074:3` to sweep `4e0cf49dd76bcbd3f24630f338f169d2d06c66b0d390c28a5d65e80ac67d7a0d` at height 133. A pristine B reported its original node ID, zero channels and 49,889 spendable sats. The passing run does not explain the earlier exit.
