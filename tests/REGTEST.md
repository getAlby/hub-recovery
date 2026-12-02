# Two-Hub recovery on a private regtest

These are opt-in Linux integration tests, not Cargo unit tests. Use only disposable keys, an empty private `REGTEST_ROOT`, and loopback networking. B is made unavailable by stopping the original process and moving its entire directory out of the active path. Its archived state is **never** read to restore B. Hub credentials and recovery inputs stay in the fixture's mode-0700 directory. Never upload that directory. The scripts do not print seeds or pass them on the command line.

## Reproduction

Use an isolated network namespace with only `lo` up; alternatively set `HUB_LOCAL_GUARD` to a trusted local bind/connect confinement launcher (Hub's HTTP server otherwise binds wildcard). Export absolute paths `HUB_BIN`, `BITCOIND`, `BITCOIN_CLI`, `RECOVERY_BIN`, `REGTEST_ROOT`. Tested with Alby Hub **v1.21.2**, Bitcoin Core **28.1**, and Blockstream-compatible electrs from `ghcr.io/vulpemventures/electrs` (amd64 OCI manifest `sha256:bbabd5b0c56f009ab726592c22572d7aff69bec62cc7de7052c9d8be97597750`; binary reports 0.4.1). No Docker needed. `REGTEST_PORT_OFFSET` defaults to 0; add it to all ports below if using multiple fixtures.

1. `python3 tests/regtest_hubs.py`: starts Core and two actual Hub processes; funds B; opens two private 600,000-sat channels; waits for both active; retains a pre-payment SCB; pays a 30,000-sat A invoice; removes B; uses A's local channel ID to force-close exactly one channel and verifies both funding outpoints in Core. A and Core stay running in this mode.
2. Start electrs using `--network regtest --db-dir "$REGTEST_ROOT/electrs" --daemon-dir "$REGTEST_ROOT/core" --daemon-rpc-addr 127.0.0.1:19843 --http-addr 127.0.0.1:19880 --jsonrpc-import`. Wait until `/blocks/tip/height` matches Core. `python3 tests/regtest_seed_sweep.py` then scans all indices without SCB, checks the discovered payout belongs to the closed channel, reviews the fee/destination, authorizes only the exact proposed txid, mines, and checks the received amount in Core. The destination is a disposable local Core wallet.
3. In a **fresh** private directory, use the backup to recover the remaining funds. Leave the recovery process running while mining blocks at intervals, so its peer's commitment and the subsequent sweep both confirm. Use A's pubkey from `evidence.jsonl`:

   ```sh
   "$RECOVERY_BIN" --use-workdir -n regtest --esplora-server http://127.0.0.1:19880 \
     -b "$REGTEST_ROOT/private/B.scb.json" --confirm-force-close \
     --peer-address "$A_PUBKEY@127.0.0.1:19860" < "$REGTEST_ROOT/private/B.seed"
   ```

4. After the recovery process **exits**, export `RECOVERY_RUN` as that directory and run `python3 tests/regtest_restore.py`. This initializes a pristine B using only the phrase, checks the original node ID, empty channel list, and exact SCB-reported spendable on-chain balance.
5. For **manual reconnect**, use a new `REGTEST_ROOT` with `REGTEST_MANUAL_RECONNECT=1 python3 tests/regtest_hubs.py`. This independent fixture never starts the SCB tool. It establishes an unspent funding outpoint, restores B with only the phrase, checks the empty channel list and node ID, invokes B's authenticated `POST /api/peers` for A, then checks whether the funding outpoint was spent. It stops all processes. To exercise a two-input sweep afterwards, restart only fixture Core with the same datadir/RPC port and `-txindex=1 -regtest -listen=0`, load the `miner` wallet if not already loaded, start electrs, then run `regtest_seed_sweep.py`.

Stop A, Core, and electrs after evaluation. Do not start recovery a second time in a used directory or while any B Hub is running. Retain the private fixture offline only as long as needed for evaluation.

## Observed results — December 2, 2026

Both independent real fixtures settled the invoice. These txids refer to private regtest chains, **not** to public explorers.

| Mixed-state fixture (run 6) | Confirmed result |
|---|---|
| Peer's already-mined commitment | `779291f5252c669ff94cf02bb4712ebfdd59d052a773701e2466d345966740ed:1`; 599,056 sats; phrase-derived P2WSH anchor index 75. A deliberately short scan of indices 0–11 found zero; 0–999 found it. |
| Exact-approved phrase-only sweep | `ee107de732448bd3c53c5507a86158107816aebb74427521a39c671492eb9c59`; 598,834 sats delivered, 222 sats fee, confirmed at height 123. No open-channel output was discovered. |
| SCB peer reconnect | One `Sending bogus ChannelReestablish` entry. A's commitment `5fd51a57ccd356a755f70146da3af6ff3e3a80e3ef81b6ac14415829a77ef3b9` spent remaining funding `e0c71eb0981440bd33794bbe40db1627d0e4ac7dc1fa209e120a270164c29138:0`, confirmed height 125; outputs included A's **30,000 sats**, i.e. the post-backup payment. Neither stale-holder broadcast warning listed in `AGENTS.md` appeared. |
| SCB sweep and pristine wallet | `d2abd449bfd80e210052fb111f18fa321b54988dc84fc94c443daca040ea0918` spent commitment output 3 (569,056 sats) into 568,945 sats, 111 sats fee, height 135. Recovery exited with no pending monitored funds. A new Hub restored from B's mnemonic reported the same node ID, zero channels and **3,368,633 sats** spendable, exactly matching recovery (includes original on-chain change, excludes the separate phrase sweep sent to the test miner). |

**Manual reconnect, independent run 7:** With one channel already closed, a pristine phrase-restored B had zero channels. The remaining funding outpoint `baee936ae7e83c978c31ea660ee354fc4ffe9a2700e3451ee301f3ab9788c1f8:1` was unspent immediately before B explicitly connected to A. The peer connected and the outpoint was spent by `fdc08029dc3d7ed9a4102849828d1e26df4a29b64a385f960767cdaf86361c84`; the channel was **not restored**. After stopping both Hubs the phrase-only scanner found both confirmed payouts, 599,056 sats (index 652) and 569,056 sats (index 990). Two-input sweep `b9127f19d2fb474630fa4a409f6c68f8c266b94811477b84e10f8232e659e039` delivered **1,167,752 sats** with a 360-sat fee; Core verified two confirmations. This proves the behavior for the tested v1.21.2 peer pair, not for every peer implementation or configuration.
