"""Own one loopback renderer for a live multi-request media worker."""
import importlib.util
import json
import os
from pathlib import Path
import signal
import sys
import threading
import time

home = Path(os.environ['OPENGPU_HOME'])
helper = home / 'media/helper/runtime.py'
sys.path.insert(0, str(helper.parent))
spec = importlib.util.spec_from_file_location('shared_media_runtime', helper)
r = importlib.util.module_from_spec(spec)
spec.loader.exec_module(r)
original_emit=r.emit
def safe_emit(event,**fields):
    try: original_emit(event,**fields)
    except BrokenPipeError:
        sys.stdout=open(os.devnull,'w')
r.emit=safe_emit
parent = int(sys.argv[1])
stamp = Path(f'/proc/{parent}/stat').read_text().rsplit(')', 1)[1].split()[19]
stopped = threading.Event()
signal.signal(signal.SIGTERM, lambda *_: stopped.set())
signal.signal(signal.SIGINT, lambda *_: stopped.set())
owner=r.live_lease_owner(home/'media')
if not owner:
    raise RuntimeError('Shared renderer requires a live media worker lease')
os.environ['OPENGPU_MEDIA_PERSISTENT_OWNER']=owner
profile = r.load_json(helper.with_name('qwen-image-v1.json'))
config = r.load_json(home / 'config.json')
budget = r.contribution_budget(r.physical_memory(), config['contribution_percent'])
container=None
marker=home/'media/shared-renderer.json'
try:
    with r.client_for(home / 'media', profile, None, budget) as client:
        container=r.load_json(home/'media/active-container.json')['name']
        client.inspect(profile)
        r.atomic_json(marker,dict(endpoint=client.endpoint,pid=os.getpid(),start_ticks=r.process_stamp(os.getpid())))
        print(json.dumps({'event': 'shared_renderer_ready', 'endpoint': client.endpoint}), flush=True)
        while not stopped.wait(1):
            try:
                if Path(f'/proc/{parent}/stat').read_text().rsplit(')', 1)[1].split()[19] != stamp:
                    break
            except FileNotFoundError:
                break
finally:
    marker.unlink(missing_ok=True)
    active=home/'media/active-container.json'
    if container and active.exists() and r.load_json(active).get('name')==container:
        r.stop_owned_container(home/'media')
