#!/usr/bin/env python3
"""Run from repo root: python3 tests/regtest.py. Linux, stdlib Python 3.

Set BITCOIND, BITCOIN_CLI, ELECTRS (Blockstream Esplora), HUB_BIN and
RECOVERY_BIN to executables, or put their normal names on PATH. Use a
loopback-only netns or set HUB_LOCAL_GUARD to a trusted confinement launcher.
Only disposable regtest funds. Private data is deleted even after failure.
"""
import hashlib
import json
import os
import secrets
import shutil
import signal
import socket
import subprocess
import tempfile
import time
from pathlib import Path

import regtest_hubs as h
import regtest_restore as restore


def offset():
    for _ in range(100):
        n = secrets.randbelow(9500)
        sockets = []
        try:
            for port in (19843, 19850, 19851, 19860, 19861, 19880, 19881, 19882):
                s = socket.socket(); sockets.append(s); s.bind(('127.0.0.1', port+n))
            return n
        except OSError:
            pass
        finally:
            for s in sockets: s.close()
    raise RuntimeError('no free test ports')


def url():
    return 'http://127.0.0.1:'+str(19880+h.OFFSET)


def explorer(path):
    with h.NET.open(url()+path, timeout=10) as r:
        return json.load(r)


def sync():
    height = h.rpc('getblockcount')
    h.wait('electrs indexed Core tip', lambda: explorer('/blocks/tip/height') == height)


def mine(n=1):
    h.rpc('generatetoaddress', n, h.rpc('getnewaddress'))
    sync()


def run_tool(label, args, wrong=False, mining=False):
    assert 'B' not in h.PROCS
    d = h.ROOT/label; d.mkdir()
    phrase = (b' '.join([b'abandon']*11+[b'about']) if wrong else
              (h.DATA/'B.seed').read_bytes().strip())
    cmd = [os.environ['RECOVERY_BIN'], '--use-workdir', '-n', 'regtest',
           '--esplora-server', url(), *args]
    # Private logs may include wallet material. Only expose allowlisted facts.
    with (d/'console').open('w+b') as out:
        p = subprocess.Popen(cmd, cwd=d, stdin=subprocess.PIPE, stdout=out,
                             stderr=subprocess.STDOUT, start_new_session=True)
        h.PROCS['recovery'] = p
        try:
            assert p.stdin is not None
            p.stdin.write(phrase+b'\n'); p.stdin.close()
            deadline = time.monotonic()+360
            while p.poll() is None and time.monotonic()<deadline:
                try: p.wait(timeout=4)
                except subprocess.TimeoutExpired:
                    if mining: mine()
            if p.poll() is None: raise RuntimeError('timeout in '+label)
            out.seek(0); text = out.read().decode(errors='replace')
            if not wrong and p.returncode != 0:
                raise RuntimeError(f'{label}: recovery exit {p.returncode}')
            return p.returncode, text, d
        finally:
            h.stop('recovery')


def spend(txid, vout):
    return explorer(f'/tx/{txid}/outspend/{vout}')


def report(folder):
    return [json.loads(line) for line in (folder/'hub-recovery-report.jsonl').read_text().splitlines()]


def traces(outs):
    # Discover transactions independently of recovery-tool output. The miner
    # funded only A; each B commitment output must be exactly one invoice.
    sweeps = {}; points = set()
    for funding in outs:
        close = spend(funding['txid'], funding['vout']); assert close['status']['confirmed']
        commitment = explorer('/tx/'+close['txid'])
        v, = [i for i,o in enumerate(commitment['vout']) if o['value']==50000]
        point = (close['txid'], v); points.add(point)
        sweep = spend(*point); assert sweep['status']['confirmed']
        tx = explorer('/tx/'+sweep['txid']); sweeps[tx['txid']] = tx
        h.event('confirmed-payout-spend', funding=funding['txid']+':'+str(funding['vout']),
                payout=point[0]+':'+str(v), payout_sat=50000, sweep=tx['txid'],
                height=sweep['status']['block_height'])
    inputs = {(i['txid'],i['vout']) for tx in sweeps.values() for i in tx['vin']}
    assert inputs == points
    total = 0
    for tx in sweeps.values():
        assert len(tx['vout'])==1
        o = tx['vout'][0]; net=o['value']; fee=tx['fee']
        assert 0<fee<net and net+fee==50000*len(tx['vin'])
        assert not h.rpc('getaddressinfo',o['scriptpubkey_address'])['ismine']
        assert h.rpc('gettxout',tx['txid'],0)['confirmations']>=1
        h.event('confirmed-sweep',txid=tx['txid'],net_sat=net,fee_sat=fee,miner_owned=False)
        total += net
    return total


def fixture(case):
    ids, outs, env = h.create()
    host='127.0.0.1:'
    h.spawn('electrs',[os.environ['ELECTRS'],'--network','regtest','--daemon-dir',str(h.CORE),
        '--db-dir',str(h.ROOT/'electrs'),'--daemon-rpc-addr',host+h.RPC_PORT,
        '--http-addr',host+str(19880+h.OFFSET),'--electrum-rpc-addr',host+str(19881+h.OFFSET),
        '--monitoring-addr',host+str(19882+h.OFFSET),'--jsonrpc-import'],h.ROOT,
        {'PATH':os.environ['PATH'],'HOME':str(h.DATA)})
    sync()
    # Phrase-restored Hub must discover historical transfers, not just watch new blocks.
    restore_env={k:v for k,v in env.items() if not k.startswith('LDK_BITCOIND_RPC_')}
    restore_env['LDK_ESPLORA_SERVER']=url()
    open_out=outs[1]
    def still_open(): return bool(h.rpc('gettxout',open_out['txid'],open_out['vout']))
    assert still_open()
    backup=['-b',str(h.DATA/'B.scb.json'),'--peer-address',ids['A']+'@'+host+str(19860+h.OFFSET)]
    if case=='scb':
        before=set(h.rpc('getrawmempool'))
        code,text,d=run_tool('unrelated-scb',backup,wrong=True)
        assert code!=0 and 'does not match' in text.lower() and not (d/'ldk_data').exists()
        assert set(h.rpc('getrawmempool'))==before and still_open()
        h.event('wrong-SCB-phrase-rejected',exit_code=code)
        code,text,d=run_tool('backup',backup,mining=True)
        rows=report(d)
        assert any(e['event']=='backup_finished' and e['no_pending_monitored_funds'] for e in rows)
        assert not any(e['event'].startswith('scan_') for e in rows)  # No phrase scan after a backup file.
        mine(2)
        log=(d/'hub-recovery.log').read_text()
        assert 'Sending bogus ChannelReestablish' in log
        for warning in ('Queueing monitor update to ensure missing channel','Got broadcast of latest holder commitment'):
            assert warning not in log
    else:
        (h.DATA/'B.scb.json').unlink()  # No backup available during any seed-only attempt.
        before=set(h.rpc('getrawmempool'))
        code,text,d=run_tool('unrelated-seed',['--seed-only'],wrong=True)
        assert code==0 and set(h.rpc('getrawmempool'))==before and still_open()
        rows=report(d)
        assert any(e['event']=='scan_started' and e['start']==0 and e['count']==1000 for e in rows)
        assert any(e['event']=='scan_finished' and e['matching_outputs']==0 for e in rows)
        assert not any(e['event'] in ('broadcast_attempt','peer_contact','seed_output') for e in rows)
        h.event('wrong-seed-only',indices=1000,matches=0)
        # A phrase alone cannot see an open channel. Recover the first payout,
        # then restore B and reconnect to A to prompt the other commitment.
        # The tool waits for its sweep to confirm, so blocks are mined while it runs.
        run_tool('already-closed',['--seed-only'],mining=True); mine(2)
        traces(outs[:1]); assert still_open()
        restore.start(restore_env,ids['B'],'reconnect-B')
        assert still_open()
        h.api('B','peers',dict(pubkey=ids['A'],address='127.0.0.1',port=19860+h.OFFSET))
        h.wait('peer closed remaining funding',lambda:not still_open()); mine(3)
        h.event('manual-reconnect-closed-channel',commitment=spend(open_out['txid'],open_out['vout'])['txid'])
        h.stop('B')
        run_tool('newly-closed',['--seed-only'],mining=True); mine(2)
    sync(); net=traces(outs)
    restore.verify(restore_env,ids['B'],net)
    h.event('case-passed',case=case,net_sat=net,gross_sat=100000,fee_sat=100000-net)


def main():
    os.umask(0o077)
    for key, name in [('BITCOIND','bitcoind'),('BITCOIN_CLI','bitcoin-cli'),('HUB_BIN','albyhub'),
                      ('ELECTRS','electrs'),('RECOVERY_BIN','hub-recovery')]:
        p=shutil.which(os.environ.get(key,name))
        if not p: raise SystemExit('missing executable: '+key+' ('+name+')')
        os.environ[key]=str(Path(p).resolve())
    sig=lambda *_: (_ for _ in ()).throw(KeyboardInterrupt())
    signal.signal(signal.SIGTERM,sig)
    digest=hashlib.sha256()
    with open(os.environ['RECOVERY_BIN'],'rb') as binary:
        for chunk in iter(lambda: binary.read(1<<20),b''): digest.update(chunk)
    with tempfile.TemporaryDirectory(prefix='two-hub-regtest-') as parent:
        for case in ('seed-only','scb'):
            h.configure(Path(parent)/case,offset())
            print(json.dumps(dict(event='case-start',case=case,recovery_sha256=digest.hexdigest())),flush=True)
            try: fixture(case)
            finally:
                for name in reversed(list(h.PROCS)): h.stop(name)


if __name__=='__main__': main()