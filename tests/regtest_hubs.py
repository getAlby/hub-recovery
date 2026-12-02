#!/usr/bin/env python3
"""Private, disposable two-Hub regtest fixture. No mainnet or remote endpoints.

Run inside a loopback-only network namespace, or set HUB_LOCAL_GUARD to a
launcher that restricts bind/connect to loopback. Paths must be absolute.
Set HUB_BIN, BITCOIND, BITCOIN_CLI and REGTEST_ROOT (a nonexistent directory).
A and Core remain live on success for recovery testing. Shut down using the
recorded process groups. No stdout/stderr from either wallet is retained.
"""
import json, os, secrets, shutil, signal, subprocess, time
from typing import Any
from pathlib import Path
from urllib.request import build_opener, ProxyHandler, Request
from urllib.error import HTTPError, URLError

NET = build_opener(ProxyHandler({}))
ROOT = Path(os.environ['REGTEST_ROOT']).resolve()
CORE = ROOT/'core'
DATA = ROOT/'private'
PW = secrets.token_urlsafe(32)
TOK = {}
PROCS = {}
OFFSET = int(os.environ.get('REGTEST_PORT_OFFSET', '0'))
RPC_PORT = str(19843 + OFFSET)


def event(name, **values):
    row = json.dumps(dict(event=name, **values), sort_keys=True)
    with (ROOT/'evidence.jsonl').open('a') as out:
        print(row, file=out)
    print(row, flush=True)


def spawn(name, cmd, path, env):
    p = subprocess.Popen(cmd, cwd=path, env=env, stdin=subprocess.DEVNULL,
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                         start_new_session=True)
    PROCS[name] = p
    (ROOT/(name+'.pgid')).write_text(str(p.pid))
    return p


def stop(name):
    p = PROCS[name]
    try:
        os.killpg(p.pid, signal.SIGTERM)
        p.wait(timeout=12)
    except subprocess.TimeoutExpired:
        os.killpg(p.pid, signal.SIGKILL)
        p.wait()
    except ProcessLookupError:
        pass


def wait(label, fn, secs=100):
    end = time.monotonic()+secs
    while time.monotonic()<end:
        try:
            val = fn()
            if val: return val
        except (URLError, ConnectionError, subprocess.CalledProcessError):
            pass
        time.sleep(1)
    raise RuntimeError('timeout: '+label)


def rpc(*args) -> Any:
    r = subprocess.run([os.environ['BITCOIN_CLI'], '-regtest', '-datadir='+str(CORE),
                        '-rpcport='+RPC_PORT, *map(str,args)], stdout=subprocess.PIPE,
                       stderr=subprocess.DEVNULL, check=True, text=True).stdout.strip()
    try: return json.loads(r)
    except ValueError: return r


def api(w, route, payload=None, method=None) -> Any:
    port = {'A':19850,'B':19851}[w]+OFFSET
    req = Request(f'http://127.0.0.1:{port}/api/'+route, method=method,
                  data=None if payload is None else json.dumps(payload).encode(),
                  headers={'Content-Type':'application/json', **({'Authorization':'Bearer '+TOK[w]} if w in TOK else {})})
    try:
        with NET.open(req,timeout=45) as r:
            s=r.read(); return json.loads(s) if s else None
    except HTTPError as e:
        # Never include the request, invoice, credentials, or raw body in errors.
        raise RuntimeError(f'{w} {route.split("/")[0]}: HTTP {e.code}') from None


def main():
    os.umask(0o077)
    ROOT.mkdir(mode=0o700); DATA.mkdir(); CORE.mkdir()
    guard=os.environ.get('HUB_LOCAL_GUARD')
    if not guard and set(os.listdir('/sys/class/net')) != {'lo'}:
        raise RuntimeError('run in loopback-only netns or supply a loopback guard')
    base={'PATH':os.environ['PATH'],'HOME':str(DATA),'TMPDIR':str(DATA),'LANG':'C'}
    spawn('core',[os.environ['BITCOIND'],'-regtest','-server','-listen=0','-dnsseed=0','-discover=0',
          '-txindex=1','-fallbackfee=0.00002','-rpcbind=127.0.0.1','-rpcport='+RPC_PORT,'-datadir='+str(CORE)], CORE,base)
    wait('bitcoind',lambda:rpc('getblockchaininfo')['chain']=='regtest')
    rpc('createwallet','miner'); miner=rpc('getnewaddress'); mine=lambda n:rpc('generatetoaddress',n,miner)
    mine(101); event('core-ready',height=rpc('getblockcount'))
    user,pwd=(CORE/'regtest/.cookie').read_text().strip().split(':',1)
    ids={}; env=base.copy()
    for i,w in enumerate(('A','B')):
        d=DATA/w; d.mkdir(); env=dict(base, NETWORK='regtest',PORT=str(19850+i+OFFSET),WORK_DIR=str(d),
          LDK_LISTENING_ADDRESSES='127.0.0.1:'+str(19860+i+OFFSET),LDK_ANNOUNCEMENT_ADDRESSES='127.0.0.1:'+str(19860+i+OFFSET),
          LDK_BITCOIND_RPC_HOST='127.0.0.1',LDK_BITCOIND_RPC_PORT=RPC_PORT,LDK_BITCOIND_RPC_USER=user,
          LDK_BITCOIND_RPC_PASSWORD=pwd,RELAY='ws://127.0.0.1:19899',MEMPOOL_API='http://127.0.0.1:19899',
          LOG_TO_FILE='false',SEND_EVENTS_TO_ALBY='false',AUTO_LINK_ALBY_ACCOUNT='false',
          HTTP_PROXY='http://127.0.0.1:19899',HTTPS_PROXY='http://127.0.0.1:19899',NO_PROXY='127.0.0.1,localhost')
        spawn(w,([guard] if guard else [])+[os.environ['HUB_BIN']],d,env)
        wait(w+' API',lambda:api(w,'info')); api(w,'setup',dict(backendType='LDK',unlockPassword=PW));
        TOK[w]=api(w,'start',dict(unlockPassword=PW))['token']
        wait(w+' running',lambda:api(w,'info').get('running'))
        ids[w]=api(w,'node/connection-info')['pubkey']; event('hub-started',hub=w,node_id=ids[w])
    (DATA/'auth.json').write_text(json.dumps({'A':TOK['A'],'B':TOK['B'],'password':PW}))
    (DATA/'B.seed').write_text(api('B','mnemonic',{'unlockPassword':PW})['mnemonic']+'\n')
    addr=api('B','wallet/address'); assert addr.startswith('bcrt1')
    for _ in range(2): rpc('sendtoaddress',addr,'0.02'); mine(1)
    wait('B funding',lambda:api('B','balances')['onchain']['spendable']>=4000000)
    api('B','peers',dict(pubkey=ids['A'],address='127.0.0.1',port=19860+OFFSET))
    for n in (1,2):
        tx=api('B','channels',dict(pubkey=ids['A'],amountSats=600000,public=False))['fundingTxId']
        wait('funding mempool',lambda:tx in rpc('getrawmempool')); mine(8)
        wait('channel active',lambda:sum(c['active'] for c in api('B','channels'))==n)
        event('channel-active',funding_txid=tx)
    scb=sorted((DATA/'B/ldk/static_channel_backups').glob('*.json'))[-1]
    shutil.copyfile(scb,DATA/'B.scb.json'); (DATA/'B.scb.json').chmod(0o400)
    invoice=api('A','invoices',dict(amount=30000000,description='local regtest'))
    paid=api('B','payments/'+invoice['invoice'],{})
    assert paid['state']=='settled';event('payment-settled',payment_hash=paid['paymentHash'])
    chans=api('B','channels'); outs=[dict(txid=c['fundingTxId'],vout=c['fundingTxVout'],channel_id=c['id']) for c in chans];
    stop('B'); (DATA/'B').rename(DATA/'B.offline-do-not-restore');event('B-wiped-from-active-path')
    # Hub's decimal user-channel ID is local to each endpoint. Use A's ID.
    a_channel=next(c for c in api('A','channels') if c['fundingTxId']==outs[0]['txid'])
    api('A','peers/'+ids['B']+'/channels/'+a_channel['id']+'?force=true',method='DELETE')
    def mixed():
        return rpc('gettxout',outs[0]['txid'],outs[0]['vout']) in ('',None) and bool(rpc('gettxout',outs[1]['txid'],outs[1]['vout']))
    wait('mixed funding outpoints',mixed); close=rpc('gettxspendingprevout',json.dumps([{'txid':outs[0]['txid'],'vout':outs[0]['vout']}]))[0]['spendingtxid'];mine(3)
    event('mixed-state',closed=outs[0],open=outs[1],peer_commitment=close,height=rpc('getblockcount'))
    if os.environ.get('REGTEST_MANUAL_RECONNECT') == '1':
        # Deliberately separate fixture: do not race a recovery process with this Hub.
        d=DATA/'B'; d.mkdir(); TOK.pop('B'); spawn('B',([guard] if guard else [])+[os.environ['HUB_BIN']],d,env)
        wait('fresh B API',lambda:api('B','info'))
        api('B','setup',dict(backendType='LDK',unlockPassword=PW,mnemonic=(DATA/'B.seed').read_text().strip()))
        TOK['B']=api('B','start',dict(unlockPassword=PW))['token']
        wait('fresh B active',lambda:api('B','info').get('running'))
        assert api('B','node/connection-info')['pubkey']==ids['B'] and not api('B','channels')
        remaining=outs[1]; outpoint={k:remaining[k] for k in ('txid','vout')}
        def spender():
            return rpc('gettxspendingprevout',json.dumps([outpoint]))[0].get('spendingtxid')
        assert rpc('gettxout',remaining['txid'],remaining['vout'])
        event('fresh-B-before-manual-connect',channels=0,open_outpoint=outpoint)
        api('B','peers',dict(pubkey=ids['A'],address='127.0.0.1',port=19860+OFFSET));
        end=time.monotonic()+35; seen_connected=False
        while time.monotonic()<end and not spender():
            seen_connected |= any(p['isConnected'] for p in api('B','peers'))
            time.sleep(0.5)
        txid=spender()
        if txid: mine(2)
        event('manual-connect-result',api_accepted=True,peer_seen_connected=seen_connected,spent_by=txid,
              funding_still_unspent=bool(rpc('gettxout',remaining['txid'],remaining['vout'])),
              restored_B_channels=len(api('B','channels') or []))
        for w in ('B','A','core'): stop(w)


if __name__=='__main__':
    try: main()
    except BaseException:
        for name in reversed(PROCS): stop(name)
        raise
