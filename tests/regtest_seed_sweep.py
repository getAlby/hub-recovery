#!/usr/bin/env python3
"""Exercise a real phrase-only proposal, exact approval, and Core confirmation.

Use a *new* fixture; RECOVERY_BIN points to the built executable. Start local
Blockstream electrs on 19880 + REGTEST_PORT_OFFSET, targeting the fixture's
Core RPC. Both B and any prior recovery process must be stopped first.
"""
import json, os, subprocess
from decimal import Decimal
from pathlib import Path
import regtest_hubs as h


def main():
    os.umask(0o077)
    assert h.rpc('getblockchaininfo')['chain']=='regtest'
    events=[json.loads(l) for l in (h.ROOT/'evidence.jsonl').read_text().splitlines()]
    mixed=next(e for e in events if e['event']=='mixed-state')
    expected={mixed['peer_commitment']}
    manual=[e for e in events if e['event']=='manual-connect-result']
    if manual:
        assert len(manual)==1
        second=manual[0]['spent_by']
        assert second and second not in expected, 'manual reconnect must spend the other funding outpoint in a distinct commitment'
        expected.add(second)
    dest=h.rpc('getnewaddress'); assert dest.startswith('bcrt1')
    common=[os.environ['RECOVERY_BIN'],'--use-workdir','--seed-only','-n','regtest','--esplora-server',
            'http://127.0.0.1:'+str(19880+h.OFFSET),'--fee-rate','2','--sweep-to',dest]
    def run(folder, extra):
        d=h.ROOT/folder; d.mkdir()
        with (h.DATA/'B.seed').open('rb') as seed:
            subprocess.run(common+extra,stdin=seed,stdout=subprocess.DEVNULL,check=True,cwd=d,timeout=300)
        return [json.loads(l) for l in (d/'hub-recovery-report.jsonl').read_text().splitlines()]
    proposal=run('seed-proposal',[])
    outs=[e for e in proposal if e['event']=='seed_output']; assert len(outs)==len(expected) and all(e['confirmed'] for e in outs)
    assert {e['outpoint'].split(':')[0] for e in outs}==expected
    plan=next(e for e in proposal if e['event']=='sweep_proposed'); txid=plan['txid']
    assert txid not in h.rpc('getrawmempool') and plan['destination']==dest
    assert plan['net_sat']+plan['fee_sat']==sum(e['value_sat'] for e in outs)
    run('seed-broadcast',['--approve-sweep',txid]); h.wait('Core mempool',lambda:txid in h.rpc('getrawmempool'))
    h.rpc('generatetoaddress',2,h.rpc('getnewaddress')); utxo=h.rpc('gettxout',txid,0)
    assert Decimal(str(utxo['value']))*100_000_000==plan['net_sat'] and utxo['confirmations']>=2
    assert utxo['scriptPubKey']['address']==dest
    inputs=h.rpc('getrawtransaction',txid,'true')['vin']
    assert len(inputs)==len(outs)
    assert {f"{v['txid']}:{v['vout']}" for v in inputs}=={e['outpoint'] for e in outs}
    h.event('seed-sweep-confirmed-by-core',txid=txid,inputs=len(inputs),fee_sat=plan['fee_sat'],
            net_sat=plan['net_sat'],confirmations=utxo['confirmations'])

if __name__=='__main__': main()
