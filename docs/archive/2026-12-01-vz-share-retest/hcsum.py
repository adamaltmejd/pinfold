import json, sys
K = ['host_bad', 'host_refusals', 'host_committed', 'host_on_main', 'guest_iters', 'guest_bad',
     'guest_committed', 'guest_on_main', 'commits_on_main', 'roots', 'tree', 'reflog_entries',
     'fsck_rc', 'clean', 'status', 'host_refused', 'guest_refused']
for l in open(sys.argv[1]):
    r = json.loads(l)
    if r.get('summary'):
        print({k: r[k] for k in K})
