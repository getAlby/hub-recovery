#!/usr/bin/env python3
"""Negative controls on a real mixed-state fixture; no wrong phrase is logged."""
import json, os, subprocess
import regtest_hubs as h


def main():
    os.umask(0o077)
    assert h.rpc('getblockchaininfo')['chain']=='regtest'
    events=[json.loads(l) for l in (h.ROOT/'evidence.jsonl').read_text().splitlines()]
    mixed=next(e for e in events if e['event']=='mixed-state')
    assert not (h.DATA/'B').exists()
    assert any(e['event']=='B-directory-deleted' for e in events)
    before=set(h.rpc('getrawmempool')); out=mixed['open']; assert h.rpc('gettxout',out['txid'],out['vout'])
    wrong=b' '.join([b'abandon']*11+[b'about'])+b'\n'  # Public BIP39 vector, not a Hub seed.
    opts=[os.environ['RECOVERY_BIN'],'--use-workdir','-n','regtest','--esplora-server','http://127.0.0.1:'+str(19880+h.OFFSET)]
    for name,args in [('wrong-scb',['-b',str(h.DATA/'B.scb.json'),'--confirm-force-close']),('wrong-seed-only',['--seed-only'])]:
        d=h.ROOT/name; d.mkdir()
        p=subprocess.run(opts+args,input=wrong,cwd=d,capture_output=True,timeout=180)
        report=d/'hub-recovery-report.jsonl'
        if name=='wrong-scb':
            assert p.returncode!=0 and not report.exists() and not (d/'ldk_data').exists()
            assert b'recovery phrase does not match backup node ID' in p.stdout+p.stderr
            h.event('wrong-SCB-phrase-rejected',exit_code=p.returncode,report_created=False)
        else:
            assert p.returncode==0
            rows=[json.loads(l) for l in report.read_text().splitlines()]
            assert next(e for e in rows if e['event']=='scan_started')['count']==1000
            assert next(e for e in rows if e['event']=='scan_finished')['matching_outputs']==0
            assert not any(e['event'] in ['sweep_proposed','seed_output','peer_contact'] for e in rows)
            h.event('wrong-seed-only',indices=1000,matches=0)
        assert set(h.rpc('getrawmempool'))==before and h.rpc('gettxout',out['txid'],out['vout'])

if __name__=='__main__': main()
