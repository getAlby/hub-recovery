#!/usr/bin/env python3
"""Verify the SCB run's final balance in a pristine B Hub; never runs recovery."""
import json, os
from pathlib import Path
import regtest_hubs as h


def main():
    os.umask(0o077)
    scb = Path(os.environ['RECOVERY_RUN'])
    events = [json.loads(l) for l in (scb/'hub-recovery-report.jsonl').read_text().splitlines()]
    result = next(e for e in events if e['event']=='backup_finished')
    assert result['no_pending_monitored_funds']
    node_id=next(e['node_id'] for e in events if e['event']=='start')
    # The recovery process must be fully stopped, not just done printing its report.
    for p in Path('/proc').glob('[0-9]*'):
        try:
            name = (p/'comm').read_bytes().strip()
        except FileNotFoundError:
            continue  # The process exited during enumeration.
        if name == b'hub-recovery':
            raise RuntimeError('stop all hub-recovery processes before restoring')
    guard=os.environ.get('HUB_LOCAL_GUARD')
    if not guard and set(os.listdir('/sys/class/net'))!={'lo'}:
        raise RuntimeError('loopback-only network required')
    d=h.DATA/'restored-B'; d.mkdir(); expected=result['wallet_spendable_sat']
    url='http://127.0.0.1:'+str(19880+h.OFFSET)
    env=dict(PATH=os.environ['PATH'],HOME=str(d),TMPDIR=str(d),NETWORK='regtest',PORT=str(19851+h.OFFSET),
             WORK_DIR=str(d),LDK_LISTENING_ADDRESSES='127.0.0.1:'+str(19861+h.OFFSET),
             LDK_ESPLORA_SERVER=url,RELAY='ws://127.0.0.1:19899',MEMPOOL_API=url,LOG_TO_FILE='false',
             SEND_EVENTS_TO_ALBY='false',AUTO_LINK_ALBY_ACCOUNT='false',HTTP_PROXY='http://127.0.0.1:19899',
             HTTPS_PROXY='http://127.0.0.1:19899',NO_PROXY='127.0.0.1,localhost')
    try:
        h.spawn('B',([guard] if guard else [])+[os.environ['HUB_BIN']],d,env)
        h.wait('B API',lambda:h.api('B','info'))
        h.api('B','setup',dict(backendType='LDK',unlockPassword=h.PW,mnemonic=(h.DATA/'B.seed').read_text().strip()))
        h.TOK['B']=h.api('B','start',dict(unlockPassword=h.PW))['token']
        h.wait('B running',lambda:h.api('B','info').get('running'))
        assert h.api('B','node/connection-info')['pubkey']==node_id and not h.api('B','channels')
        h.api('B','wallet/sync',{})
        h.wait('restored balance',lambda:h.api('B','balances')['onchain']['spendable']==expected)
        h.event('restored-B-verified',node_id=node_id,spendable_sat=expected,channels=0)
    finally:
        if 'B' in h.PROCS: h.stop('B')

if __name__=='__main__': main()
