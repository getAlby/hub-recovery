# Alby Hub Recovery

Use your static channel backup first. With your permission, this tool reconnects to the peers listed in the backup so that they can close the monitored channels using their latest state. An optional [seed scan](#seed-scan-for-missing-channels) looks for eligible outputs from peer closures that the backup does not cover.

[Learn more about Alby Hub backups](https://guides.getalby.com/user-guide/alby-hub/backups-and-recover).

## Attention

> Before proceeding: If you are a subscriber with your Alby Hub on Alby Cloud, please contact Alby Support to check if VSS is enabled for your account. VSS (Virtual Static Storage) allows you to recover your channels along with the funds. This feature is enabled by default for all Cloud Hubs created after December 9, 2024 (Hub version `1.11.1`).  
> If your Hub was created after this date, simply start a new Hub, go to **Advanced > Import Recovery Phrase**, and recover your channels without force-closing them. You don’t need this guide or the recovery tool.  

If VSS is not enabled or you’re using a self-hosted/free Hub, follow these steps:

> **Important:** Always run the recovery tool in a **new, empty folder** that contains only the tool and your channel backup file. See [Running the recovery again](#running-the-recovery-again).

## Quick Start

1. Download the latest release.

2. Create a new, empty folder (for example `hub-recovery-1`) and move the tool into it.

3. Choose one of these options:  

   **A) If you have an Alby Account:**  
   Download the channel backup file from <https://getalby.com/backups/> and place it in the new folder, next to the tool.

   **B) If you do not have an Alby Account:**  
   Copy the channel backup file into the new folder, next to the tool, and rename it to `channel-backup.json`.  
   You can find this file in your Alby Hub directory at `WORK_DIR/ldk/static_channel_backups`.  
   Refer to the `WORK_DIR` for your operating system here:  
   <https://github.com/adrg/xdg?tab=readme-ov-file#xdg-base-directory>  

   **Important:** Most users should choose option A. Option B is for advanced users without an Alby Account.

4. Stop your Alby Hub and keep it stopped. Launch the tool, check the listed channels and peers, then type `FORCE CLOSE` only if you intend to close them irreversibly and pay the on-chain fees. A peer may also choose to close another channel associated with the same node ID. Press Enter to cancel. `--confirm-force-close` is the equivalent explicit approval for unattended SCB runs.

5. Once the recovery process starts, the application will periodically display the wallet balance. Keep it running until it finishes. If you have to stop it (with `Ctrl+C`), see [Running the recovery again](#running-the-recovery-again) before starting it again.

6. The application will exit automatically when the recovery process is complete.

## Usage

### Windows Users

- Download the `hub-recovery-windows-x86_64.exe` file from the releases page: <https://github.com/getAlby/hub-recovery/releases>  
- Create a new, empty folder and move the tool and your channel backup file into it.  
- Double-click the tool to execute it.  
- Follow the instructions in the terminal window.

### Linux Users

- Download the `hub-recovery-linux-*` file from the releases page: <https://github.com/getAlby/hub-recovery/releases>  
- Create a new, empty folder and move the tool and your channel backup file into it, for example:

  ```bash
  mkdir ~/hub-recovery-1
  mv ~/Downloads/hub-recovery-linux-* ~/Downloads/channel-backup.* ~/hub-recovery-1/
  ```

- Open the terminal and navigate to the new folder with the `cd` command:

  ```bash
  cd ~/hub-recovery-1
  ```

- Make the file executable by running:

  ```bash
  chmod +x hub-recovery-linux-*
  ```

- Run the tool from the terminal:

  ```bash
  ./hub-recovery-linux-*
  ```

- Follow the on-screen instructions.

### macOS Users

- Download the `hub-recovery-macos` file from the releases page: <https://github.com/getAlby/hub-recovery/releases>  
- Create a new, empty folder and move the tool and your channel backup file into it, for example:

  ```bash
  mkdir ~/hub-recovery-1
  mv ~/Downloads/hub-recovery-macos ~/Downloads/channel-backup.* ~/hub-recovery-1/
  ```

- Open the terminal and navigate to the new folder with the `cd` command:

  ```bash
  cd ~/hub-recovery-1
  ```

- To allow the tool to run, remove the quarantine attribute by running:

  ```bash
  xattr -d com.apple.quarantine ./hub-recovery-macos
  ```

- Run the tool from the terminal:

  ```bash
  ./hub-recovery-macos
  ```

- Follow the on-screen instructions.

### Additional Notes

- The tool stores its data (`ldk_data`, `hub-recovery.state`) next to the tool, and its log file (`hub-recovery.log`) in the folder you run it from. Keep the folder after the recovery until you have verified that the funds are fully recovered.
- If the backup workflow immediately reports no pending monitored funds without recovering anything, wait 5 minutes and try again in a **new folder** (see [Running the recovery again](#running-the-recovery-again)).
- Your share of a channel is unknown until your channel peer has closed the channel on-chain and the closing transaction has confirmed, because the backup only contains the channel state at the time it was made. Until then, the tool lists the channel under "Channels being closed" with its size and shows "unknown amount" as pending. The real amount then appears under "Pending sweep".
- As soon as the sweep transaction is broadcast, the swept funds are included in "Spendable" and listed under "Sweeping" (unconfirmed) and then "Swept" until the sweep transaction has 6 confirmations. The tool then exits.
- The recovery process may take anywhere from a few hours to up to two weeks, depending on network conditions and the number of open channels.
- It is recommended to wait until funds are fully recovered before starting the Alby Hub again. However, if you do start it before recovery is complete, the Alby Hub may not recognize the new UTXOs. In that case, perform a full re-scan via **Settings > Debug Tools > Reset Router > All**.
- After your funds are recovered, you can start a new Hub using the same seed phrase. Although the best practice is once the funds are recovered, move on to a brand new Alby Hub with its own new seed phrase and move your funds there.

#### Version Compatibility

*Channel backups are dependent on LDK version which is not always backward-compatible.*

- hub-recovery v0.3.2: Channel backups created in Alby Hub v1.21.2 +
- hub-recovery v0.2.1: Channel backups created in Alby Hub < v1.21.2 **see warning below**.

**Warning:** v0.2.2 and older allow the tool to be restarted in the same folder, which can lose your funds (see [How the recovery works](#how-the-recovery-works)). If you use one of these versions, always use a new folder for every run.

### Build From Source Code

***(For Advanced Users Only)***  

You can build the tool directly from the source code on macOS or Linux by running:

```bash
cargo build --release
```

The binary will be stored in `target/release/hub-recovery`.

Do not run the tool inside `target/release`. Copy the binary into a new, empty folder together with your static channel backup file renamed to `channel-backup.json`, then start the recovery process from that folder:

```bash
mkdir ~/hub-recovery-1
cp target/release/hub-recovery ~/hub-recovery-1/
cp /path/to/channel_backup.json ~/hub-recovery-1/channel-backup.json
cd ~/hub-recovery-1
./hub-recovery
```

Alternatively, specify the backup file path with the `-b` option:

```bash
./hub-recovery -b /path/to/channel_backup.json
```


## Seed scan for missing channels

**First resolve the channels you can recover from a backup.** For a partial backup, add `--scan-seed` to the normal recovery invocation. The scanner starts only after the monitor-based recovery finishes and its node stops. If the backup cannot be opened, the tool stops; it does not silently switch modes. If no usable backup exists, use `--seed-only`. This mode never starts a Lightning node and cannot close a channel.

1. Identify missing peers from your own records, channel-opening invoices, or your LSP. Ask each operator privately: “My node ID is `<public node ID>`. I've lost my channel state. Please force-close our channel using **your latest commitment** and send me the closing transaction ID.” The tool prints your public node ID. Never send anyone your recovery phrase. `--peer-address` only overrides the address of a peer already listed in a backup. Reconnection alone does not guarantee closure of a missing channel.
2. In a fresh recovery folder, run `./hub-recovery --seed-only`. The default is **discovery only**: no signing, spending, or broadcast. For scans, use a trusted Esplora endpoint (preferably your own) with `--esplora-server`; it sees all queried addresses and can link them. Select the corresponding network with `-n`.
3. If a peer has not closed yet, or a close is not confirmed, use `--scan-interval 600` to repeat the scan in the **same running process**, or start a new run later in a **fresh folder**. `Ctrl+C` requests a stop; do not restart until the current process has exited. A scan is a snapshot, not evidence that no other funds exist. Indices 0 through 999 are scanned by default; `--scan-start` and `--scan-count` narrow that range at the cost of potentially missing an output.
4. To spend confirmed matches, use `--sweep-to` with a receiving address **you control**, on the correct network, and set `--fee-rate` in sat/vB. Compare the destination, amount after fees, fee, and transaction ID. In a terminal, type the **full proposed txid** to authorize that exact transaction; press Enter to decline. For unattended use, first review the proposal without approval, then use a **new folder** and pass `--approve-sweep <reviewed-txid>` with the same options. A changed transaction isn't authorized. The ordinary backup sweeper remains independent and uses the Hub wallet automatically.

```bash
# Backup covers some but not all channels
./hub-recovery -b channel-backup.json --scan-seed
# No backup: read-only discovery, repeat every ten minutes
./hub-recovery --seed-only --scan-interval 600
# In a fresh folder: review a sweep; this example specifies 2 sat/vB, not a fee recommendation
./hub-recovery --seed-only --sweep-to YOUR_RECEIVING_ADDRESS --fee-rate 2
```

**Compatibility:** This fallback targets Alby Hub's embedded **LDK** backend, only for channels created or spliced with LDK's v2 remote-key derivation enabled. [Alby Hub v1.21.2](https://github.com/getAlby/hub/releases/tag/v1.21.2) is the earliest published build verified: its Linux x86_64 native binding enables that setting (binding SHA-256 `ce7564fdcae1214d28ba14c473b770fda5e4eb630a7d77afa9e0091d1947d985`). v1.21.1 is a source tag, not a published GitHub release. Merely upgrading an older channel does not retrofit its keys. This is not a general seed-based recovery tool for other backends, our own commitment transactions, HTLCs, penalties, funding outputs, or already-spent outputs. It cannot infer your channel inventory or prove recovery of your entire balance.

**Report:** `hub-recovery-report.jsonl` in the recovery directory records the public node ID, backup channels and peer connection outcomes, scan ranges and matching outpoints, sweep proposals and broadcast attempts/submissions. It contains sensitive wallet metadata; keep it private. Peer connection is not proof of closure. Submission is not confirmation: check the transaction in your wallet or a trusted explorer. If a broadcast returns an error, check the proposed txid before retrying.

## While Running the Tool

The tool will prompt for your seed phrase. Avoid entering the seed phrase as a command line argument to prevent it from being stored in shell history.

Once started, the tool will periodically display your wallet balance. After all funds are swept, the tool will exit. You can stop the tool with `Ctrl+C`, but never start it again in the same folder; see [Running the recovery again](#running-the-recovery-again).

For all available options, run:

```bash
hub-recovery -h
```

## Running the recovery again

If you stopped the tool, it crashed, your computer restarted, or you were asked to try again, **do not** start it again in the same folder. Instead:

1. Make sure no other copy of the recovery tool is running.
2. Create a new, empty folder (for example `hub-recovery-2`).
3. Copy **only** the recovery tool and your channel backup file into the new folder. Do not copy `ldk_data`, `hub-recovery.state` or any other file from the previous folder.
4. Run the recovery tool from the new folder, as described in [Usage](#usage).

Keep the previous folder: its files (especially `hub-recovery.log`) can help if you need to contact support. Funds that were already recovered by a previous run are in your on-chain wallet and will show up in the new run too.

The tool refuses to start in a folder that contains `ldk_data`, `hub-recovery.state`, or `hub-recovery-report.jsonl` from a previous run. It never changes or deletes those files.

## If a peer's address has changed

The backup contains each channel peer's address (`peer_socket_address`) from the time the backup was made. If the peer has moved to a new address since then, or the backup has no address for it, the tool prints the peer under "Failed to connect to the following peers" (and `hub-recovery.log` shows `failed to connect to peer` or `no valid address for peer`). The funds of that peer's channels are not lost, but they are only recovered once the tool can connect to the peer.

1. Find the peer's current address (`<host>:<port>`). The peer is shown by its node ID (the `peer_id` in the backup). For a public node, such as an LSP, you can look up its node ID on a Lightning explorer such as <https://amboss.space> or <https://mempool.space/lightning>. Otherwise, ask the peer or contact [support](#need-help).
2. Run the recovery again in a **new, empty folder** (see [Running the recovery again](#running-the-recovery-again)) and pass the new address with the `--peer-address` option. It overrides the address in the backup file, works with both encrypted and unencrypted backup files, and can be repeated for several peers (use the file name of the tool you downloaded):

   ```bash
   ./hub-recovery-linux-x86_64 --peer-address <node_id>@<host>:<port>
   ./hub-recovery-linux-x86_64 --peer-address <node_id_1>@<host_1>:<port_1> --peer-address <node_id_2>@<host_2>:<port_2>
   ```

Channels whose peers already closed them in a previous run are not affected by running the recovery again.

## How the recovery works

***(Technical details)***

A static channel backup contains, for every channel, the peer's node ID and address and an LDK **channel monitor**. The channel monitor is a snapshot of the channel's state **at the time the backup was made**, usually when the channel was opened. After every payment the channel state moves on, so the monitor in the backup is normally **outdated**: its commitment transaction (our version of the channel state, which our node can sign and publish) has since been **revoked**. If our node ever publishes that revoked commitment transaction, the peer can claim the entire channel balance with a penalty transaction.

The recovery therefore never publishes our own commitment transaction. Instead, it gets the peer to close the channel with the peer's **latest** state:

1. The tool starts an LDK node from your seed phrase, restores the channel monitors from the backup, and starts with an **empty channel manager**: the node does not know about any open channels.
2. It connects to each peer. The peer sends `channel_reestablish` for the channel. Because the channel is unknown, LDK replies with a deliberately invalid `channel_reestablish`, which tells the peer that we have lost our channel state.
3. The peer force-closes the channel by publishing **its own latest commitment transaction**.
4. Our output in the peer's commitment transaction pays to a key derived from your seed phrase and has no penalty path, so it is safe to claim even though our backup is outdated. The restored channel monitor recognises the output and the tool sweeps it to your on-chain wallet.

This is only safe when LDK starts **without any channel manager data**. When the tool runs, LDK saves a channel manager that has no channels. If the tool is started again in the same folder, LDK reloads that channel manager, finds channel monitors without a matching channel and, to protect a normal node, force-closes them by publishing **our** commitment transaction from the monitor. That transaction is the outdated, revoked state from the backup, and the peer can take the whole channel balance with a penalty transaction. This happens:

- if the peer was unreachable during the first run and never closed the channel, or
- if the peer did close the channel, but its closing transaction was not yet confirmed when the tool was started again: our outdated commitment transaction can replace it in the mempool because it pays a higher fee.

For this reason the tool must be run in a **fresh folder every time**, and it refuses to start in a folder that has already been used. In addition, the tool refuses to publish our commitment transaction from a restored channel monitor (see below), which also prevents this.

What the recovery relies on:

- **The peer force-closes the channel.** There is no guarantee that it does: the peer is not obliged to act on our `channel_reestablish`. It is in the peer's own interest (otherwise its share of the channel stays locked as well), and standard Lightning node software force-closes automatically. If the peer is offline, the funds stay in the channel until the peer comes back online and closes it; run the tool again (in a new folder) to try again. If the peer's address has changed, see [If a peer's address has changed](#if-a-peers-address-has-changed).
- **The peer closes with its latest state.** Because our backup is outdated, our node cannot detect or penalize a peer that publishes one of its own *older* commitment transactions from after the backup was made.

The tool never publishes our commitment transaction from the backup: while channel monitors are restored, LDK refuses to broadcast any transaction that spends a channel's funding output, which in a recovery can only be our own commitment transaction. This matters if a payment was in flight when the backup was made: once that payment has timed out, LDK wants to go on-chain and publish our outdated commitment transaction. The log then shows `Refusing to broadcast transaction <txid> spending the funding output of a restored channel monitor` (repeated for new blocks), and the recovery continues normally. Older versions of the tool published that transaction, so backups with payments in flight were not safe to recover with them.

### Debugging: log lines of a successful recovery

For each channel, `hub-recovery.log` shows:

1. The tool asked the peer to close the channel:

   ```
   DEBUG lightning::ln::channelmanager] Sending bogus ChannelReestablish for unknown channel 5feb7af6c420832072850caa88bb40e671f572a716e033becada36069a7e6f5a to force channel closure
   ```

2. The peer's closing transaction has confirmed:

   ```
   INFO lightning::chain::channelmonitor] Channel 5feb7af6c420832072850caa88bb40e671f572a716e033becada36069a7e6f5a closed by funding output spend in txid b8b2b426ff9a5bc5d2e1926896c91811ad99a9a706623e9c9c037691221c82e7
   ```

The channel ID and transaction ID will be different for your channels.

### Need Help?

Reach out to our support at <https://getalby.com/help> , here to assist! 😊

### Mutinynet

You can test the tool on Mutinynet with the following command (in a new, empty folder): `./hub-recovery-linux-x86_64  -n signet --esplora-server https://mutinynet.com/api`

See [AGENTS.md](AGENTS.md) for the end-to-end test on Mutinynet. For its unattended SCB recovery command, add `--confirm-force-close` only after verifying the intended test channels. The corresponding completion message is now `Backup recovery finished`.
