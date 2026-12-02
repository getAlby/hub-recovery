"""Restore only the phrase into an empty Hub; no monitor, SCB or wallet DB."""
import os
import regtest_hubs as h


def start(env, node_id, label):
    assert 'B' not in h.PROCS and 'recovery' not in h.PROCS
    d = h.DATA / label
    d.mkdir()
    guard = os.environ.get('HUB_LOCAL_GUARD')
    h.TOK.pop('B', None)
    h.spawn('B', ([guard] if guard else []) + [os.environ['HUB_BIN']], d,
            dict(env, WORK_DIR=str(d)))
    h.wait('restored B API', lambda: h.api('B', 'info'))
    h.api('B', 'setup', dict(backendType='LDK', unlockPassword=h.PW,
                             mnemonic=(h.DATA/'B.seed').read_text().strip()))
    h.TOK['B'] = h.api('B', 'start', dict(unlockPassword=h.PW))['token']
    h.wait('restored B running', lambda: h.api('B', 'info').get('running'))
    assert h.api('B', 'node/connection-info')['pubkey'] == node_id
    assert not h.api('B', 'channels')


def verify(env, node_id, expected):
    start(env, node_id, 'final-B')
    h.api('B', 'wallet/sync', {})
    h.wait('exact confirmed balance in fresh B',
           lambda: h.api('B', 'balances')['onchain']['spendable'] == expected)
    h.event('restored-B-verified', node_id=node_id, spendable_sat=expected, channels=0)
