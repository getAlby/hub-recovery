"""Private fixture helpers for regtest.py; never use with an existing wallet."""
import json, os, secrets, shutil, signal, subprocess, time
from typing import Any
from pathlib import Path
from urllib.request import build_opener, ProxyHandler, Request
from urllib.error import HTTPError, URLError

# Every harness imports this module; fail before any fixture side effects.
if not __debug__:
    raise SystemExit('fixture assertions must not be disabled (run without -O)')

NET = build_opener(ProxyHandler({}))
PW = secrets.token_urlsafe(32)
TOK = {}
PROCS = {}
def configure(root, offset):
    global ROOT, CORE, DATA, OFFSET, RPC_PORT
    ROOT, CORE, DATA = root, root/'core', root/'private'
    OFFSET, RPC_PORT = offset, str(19843 + offset)
    TOK.clear()
    PROCS.clear()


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
    return p


def stop(name):
    p = PROCS.pop(name)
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


def create():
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
    (DATA/'B.seed').write_text(api('B','mnemonic',{'unlockPassword':PW})['mnemonic']+'\n')
    opener,recipient='A','B'
    addr=api(opener,'wallet/address'); assert addr.startswith('bcrt1')
    for _ in range(2): rpc('sendtoaddress',addr,'0.02'); mine(1)
    wait('opener funding',lambda:api(opener,'balances')['onchain']['spendable']>=4000000)
    api('B','peers',dict(pubkey=ids['A'],address='127.0.0.1',port=19860+OFFSET))
    for n in (1,2):
        capacity=90000 if n==1 else 600000
        tx=api(opener,'channels',dict(pubkey=ids[recipient],amountSats=capacity,public=False))['fundingTxId']
        wait('funding mempool',lambda:tx in rpc('getrawmempool')); mine(8)
        wait('channel active',lambda:sum(c['active'] for c in api('B','channels'))==n)
        event('channel-active',funding_txid=tx,opener=opener,capacity_sat=capacity)
        if n==1:
            wait('first channel usable for sender',lambda:any(c['active'] for c in api('A','channels')))
            invoice=api('B','invoices',dict(amount=50000000,description='local regtest one'))
            paid=api('A','payments/'+invoice['invoice'],{}); assert paid['state']=='settled' and paid['amount']==50000000
            event('payment-settled',sender='A',recipient='B',amount_sat=50000,payment_hash=paid['paymentHash'])
    funding={c['fundingTxId'] for c in api('B','channels')}
    assert len(funding)==2
    def complete_backup():
        for path in sorted((DATA/'B/ldk/static_channel_backups').glob('*.json'),reverse=True):
            try:
                raw=path.read_bytes(); scb=json.loads(raw)
            except (FileNotFoundError,json.JSONDecodeError):
                continue  # Hub may still be writing this snapshot.
            if ({c['funding_tx_id'] for c in scb['channels']}==funding
                    and len(scb['monitors'])==2 and scb['node_id']==ids['B']):
                return raw
    (DATA/'B.scb.json').write_bytes(wait('SCB covering both funded channels',complete_backup))
    (DATA/'B.scb.json').chmod(0o400)
    amount=50000000
    wait('all channels usable for sender',lambda:sum(c['active'] for c in api(opener,'channels'))==2)
    invoice=api(recipient,'invoices',dict(amount=amount,description='local regtest'))
    paid=api(opener,'payments/'+invoice['invoice'],{})
    assert paid['state']=='settled' and paid['amount']==amount
    event('payment-settled',sender=opener,recipient=recipient,amount_sat=amount//1000,payment_hash=paid['paymentHash'])
    chans=api('B','channels'); outs=[dict(txid=c['fundingTxId'],vout=c['fundingTxVout'],channel_id=c['id']) for c in chans];
    stop('B')
    balances=[c['localBalance']//1000 for c in chans]; assert len(balances)==2 and min(balances)>1000
    event('B-channel-balances',hub_estimate_sat=balances)
    # ROOT was exclusively created above. Require the exact private, owned,
    # nonsymlinked tree; retain only the intentionally exported seed and SCB.
    victim=DATA/'B'; assert victim==ROOT/'private'/'B' and victim.resolve()==victim
    for directory in (ROOT, DATA, victim):
        assert directory.is_dir() and not directory.is_symlink() and directory.stat().st_uid==os.getuid() and directory.stat().st_mode & 0o077==0
    assert shutil.rmtree.avoids_symlink_attacks and (victim/'ldk').is_dir() and (victim/'nwc.db').is_file()
    shutil.rmtree(victim); assert not os.path.lexists(victim)
    event('B-directory-deleted',archived=False,exists_after=False)
    # Hub's decimal user-channel ID is local to each endpoint. Use A's ID.
    a_channel=next(c for c in api('A','channels') if c['fundingTxId']==outs[0]['txid'])
    api('A','peers/'+ids['B']+'/channels/'+a_channel['id']+'?force=true',method='DELETE')
    def mixed():
        return rpc('gettxout',outs[0]['txid'],outs[0]['vout']) in ('',None) and bool(rpc('gettxout',outs[1]['txid'],outs[1]['vout']))
    wait('mixed funding outpoints',mixed); close=rpc('gettxspendingprevout',json.dumps([{'txid':outs[0]['txid'],'vout':outs[0]['vout']}]))[0]['spendingtxid'];mine(3)
    event('mixed-state',closed=outs[0],open=outs[1],peer_commitment=close,height=rpc('getblockcount'))
    return ids, outs, env
