"""Owned, loopback-only Qwen Image request batching. No remote code or workflows."""
import argparse
import base64
import contextlib
try:
    import fcntl
except ImportError:
    fcntl = None
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import threading
import time
import urllib.request
import uuid

PROFILE_ID = 'qwen-image-bf16-batched-832x480-v1'
IMAGE = 'vllm/vllm-omni@sha256:6da195b87ca635601559ea11a6dd175758b0fa68cbada3a4529e01f36bc92df1'
REVISION = '75e0b4be04f60ec59a75f475837eced720f823b6'
MANIFEST_SHA256 = '29920cf946b719a7b3fe7e883a2255048c9ac7d212d17fc1da4ab1648ccba570'
MINIMUM = 80 * 1024**3


def read(path):
    return json.loads(Path(path).read_text())


def atomic(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_name(path.name+'.'+uuid.uuid4().hex+'.tmp')
    temporary.write_text(json.dumps(value))
    os.replace(temporary, path)


def stamp(pid):
    try:
        return Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()[19]
    except (FileNotFoundError, ProcessLookupError):
        return None


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self,*args,**kwargs):return None


def request(endpoint, body=None, limit=32*1024**2, timeout=10):
    req = urllib.request.Request(endpoint,
          data=None if body is None else json.dumps(body).encode(),
          headers={'Content-Type': 'application/json'})
    with urllib.request.build_opener(NoRedirect).open(req, timeout=timeout) as response:
        data = response.read(limit+1)
    if len(data)>limit:
        raise ValueError('Image response exceeds size bound')
    return json.loads(data) if data else {}


def validate_config(home, cap):
    config = read(home/'media/qwen-batch/config.json')
    if config.get('image') != IMAGE or config.get('revision') != REVISION or config.get('profile_id') != PROFILE_ID:
        raise ValueError('Unqualified Qwen batching configuration')
    total = int(next(l.split()[1] for l in Path('/proc/meminfo').read_text().splitlines() if l.startswith('MemTotal:')))*1024
    if total*cap//100 < MINIMUM:
        raise ValueError('Qwen batching requires at least 80 GiB of contributed memory')
    models = Path(config['model_path']).resolve(strict=True)
    if models != (home/'media/qwen-batch/models/Qwen-Image').resolve():
        raise ValueError('Model path must be inside the owned batching directory')
    manifest = read(home/'media/qwen-batch/checkpoint-manifest.json')
    if (hashlib.sha256(json.dumps(manifest,sort_keys=True,separators=(',',':')).encode()).hexdigest()!=MANIFEST_SHA256
        or manifest['repo']!='Qwen/Qwen-Image' or manifest['revision']!=REVISION):
        raise ValueError('Checkpoint revision mismatch')
    for file in manifest['files']:
        path = (models/file['path']).resolve(strict=True)
        if not path.is_relative_to(models) or path.stat().st_size!=file['size']:
            raise ValueError('Missing or changed Qwen checkpoint')
    return config, models


def serve(home, parent, cap):
    config, models = validate_config(home, cap)
    parent_stamp = stamp(parent)
    if not parent_stamp:
        raise ValueError('Media worker parent is unavailable')
    directory = home/'media/qwen-batch'
    marker = home/'media/qwen-batch/active.json'
    stop = threading.Event()
    signal.signal(signal.SIGTERM, lambda *_: stop.set())
    signal.signal(signal.SIGINT, lambda *_: stop.set())
    name = 'opengpu-qwen-batch-'+uuid.uuid4().hex
    container = None
    bootstrap = directory/'engine.py'
    bootstrap.write_text("""import runpy,sys,threading,time,json,os,torch
budget=int(os.environ['OPENGPU_QWEN_BUDGET'])
total=torch.cuda.get_device_properties(0).total_memory
torch.cuda.set_per_process_memory_fraction(min(1.0,budget/total),0)
def watchdog():
 while True:
  try:
   lease=json.load(open('/lease/lease.json'))
   if lease['owner']!=os.environ['OPENGPU_QWEN_OWNER'] or lease['expires_at']<time.time():os._exit(70)
  except Exception:os._exit(70)
  time.sleep(5)
threading.Thread(target=watchdog,daemon=True).start()
from vllm_omni.diffusion.models.qwen_image.pipeline_qwen_image import QwenImagePipeline
original=QwenImagePipeline.forward
def forward(self,req):
 print('qwen_batch_forward '+json.dumps({'size':len(req.prompts)}),flush=True)
 torch.cuda.reset_peak_memory_stats()
 result=original(self,req)
 print('qwen_batch_memory '+json.dumps({'size':len(req.prompts),'peak_allocated_bytes':torch.cuda.max_memory_allocated()}),flush=True)
 return result
QwenImagePipeline.forward=forward
sys.argv[0]='vllm'
runpy.run_module('vllm.entrypoints.cli.main',run_name='__main__')
""")

    def watch():
        while not stop.wait(1):
            if stamp(parent)!=parent_stamp:
                stop.set()
                return

    threading.Thread(target=watch, daemon=True).start()
    try:
        if marker.exists():
            previous=read(marker)
            if stamp(previous.get('pid',0))==previous.get('start_ticks'):
                raise RuntimeError('Another owned Qwen engine is still running')
            inspected=subprocess.run(['docker','inspect',previous['container']],capture_output=True,text=True,timeout=15)
            if inspected.returncode:
                if 'No such object' not in inspected.stderr and 'No such container' not in inspected.stderr:
                    raise RuntimeError('Cannot inspect the previous Qwen container')
            else:
                old=json.loads(inspected.stdout)[0]
                if (old['Name']!='/'+previous['name'] or not previous['name'].startswith('opengpu-qwen-batch-')
                    or old['Config']['Labels'].get('opengpu.qwen-batch.owner')!=str(previous['pid'])):
                    raise ValueError('Stale Qwen container ownership does not match')
                subprocess.run(['docker','stop','--timeout','20',old['Id']],check=True,timeout=30,stdout=subprocess.DEVNULL)
                subprocess.run(['docker','rm',old['Id']],check=True,timeout=15,stdout=subprocess.DEVNULL)
            marker.unlink()
        lease=read(home/'media/lifecycle/lease.json')
        command = ['docker','run','-d','--name',name,'--label','opengpu.qwen-batch.owner='+str(os.getpid()),
                   '--log-opt','max-size=10m','--log-opt','max-file=2',
                   '--gpus','all','--ipc','host','-p','127.0.0.1::8091',
                   '-v',str(models)+':/models/Qwen-Image:ro',
                   '-v',str(bootstrap)+':/engine.py:ro',
                   '-v',str(home/'media/lifecycle')+':/lease:ro',
                   '-e','OPENGPU_QWEN_OWNER='+lease['owner'],
                   '-e','OPENGPU_QWEN_BUDGET='+str(int(next(l.split()[1] for l in Path('/proc/meminfo').read_text().splitlines() if l.startswith('MemTotal:')))*1024*cap//100),
                   '-e','HF_HUB_OFFLINE=1',
                   '--entrypoint','python',IMAGE,'/engine.py','serve','/models/Qwen-Image',
                   '--omni','--host','0.0.0.0','--port','8091','--max-num-seqs','5',
                   '--request-batch-max-wait-ms','200','--init-timeout','1800','--stage-init-timeout','1800']
        container = subprocess.check_output(command, text=True, timeout=60).strip()
        info = json.loads(subprocess.check_output(['docker','inspect',container], text=True))[0]
        port = info['NetworkSettings']['Ports']['8091/tcp'][0]['HostPort']
        endpoint = 'http://127.0.0.1:'+port
        atomic(marker, dict(container=container, name=name, pid=os.getpid(), start_ticks=stamp(os.getpid()),
                            endpoint=endpoint, ready=False))
        deadline = time.monotonic()+1800
        while not stop.is_set():
            info=json.loads(subprocess.check_output(['docker','inspect',container],text=True))[0]
            if not info['State']['Running']:
                raise RuntimeError('Owned Qwen engine exited during startup')
            try:
                request(endpoint+'/health')
                break
            except Exception:
                if time.monotonic()>deadline:
                    raise TimeoutError('Qwen engine startup exceeded 30 minutes')
                print(json.dumps(dict(event='qwen_batch_loading')), flush=True)
                stop.wait(10)
        if stop.is_set():
            return
        atomic(marker, dict(container=container, name=name, pid=os.getpid(), start_ticks=stamp(os.getpid()),
                            endpoint=endpoint, ready=True))
        print(json.dumps(dict(event='shared_renderer_ready',endpoint=endpoint)), flush=True)
        stop.wait()
    finally:
        if container:
            info=json.loads(subprocess.check_output(['docker','inspect',container],text=True))[0]
            if info['Config']['Labels'].get('opengpu.qwen-batch.owner')==str(os.getpid()):
                subprocess.run(['docker','stop','--timeout','30',container],timeout=45,check=True,stdout=subprocess.DEVNULL)
                subprocess.run(['docker','rm',container],timeout=15,check=True,stdout=subprocess.DEVNULL)
        if marker.exists() and read(marker).get('pid')==os.getpid():
            marker.unlink()


def generate(home, root, endpoint, cap, prompt, seed):
    validate_config(home, cap)
    marker=read(home/'media/qwen-batch/active.json')
    if (not marker.get('ready') or marker.get('endpoint')!=endpoint
        or not endpoint.startswith('http://127.0.0.1:')
        or stamp(marker.get('pid',0))!=marker.get('start_ticks')):
        raise ValueError('Owned Qwen renderer is unavailable')
    if root.parent != home/'media/concurrent-jobs':
        raise ValueError('Qwen request must use an isolated worker directory')
    uuid.UUID(root.name)
    if not 0<=seed<2**63 or not prompt or len(prompt)>16000:
        raise ValueError('Invalid image prompt or seed')
    started=time.monotonic()
    # Claims arrive individually over the gateway. Coalesce at most 1.25 s so
    # the native scheduler sees a burst, rather than starting a one-item wave.
    gate=home/'media/qwen-batch/admission.json'
    lock=home/'media/qwen-batch/admission.lock'
    with lock.open('a') as held:
        fcntl.flock(held,fcntl.LOCK_EX)
        wave=read(gate) if gate.exists() else {}
        if wave.get('deadline',0)<=started:
            wave=dict(deadline=started+1.25,members=0)
        wave['members']+=1
        if wave['members']>=5:wave['deadline']=time.monotonic()
        atomic(gate,wave)
    while time.monotonic()<read(gate)['deadline']:
        time.sleep(0.01)
    result=request(endpoint+'/v1/images/generations',dict(model='/models/Qwen-Image',
        prompt=prompt,negative_prompt='',seed=seed,n=1,size='832x480',
        num_inference_steps=30,true_cfg_scale=4.0,response_format='b64_json'),timeout=1800)
    if len(result.get('data',[]))!=1:
        raise ValueError('Expected one result per image request')
    data=base64.b64decode(result['data'][0]['b64_json'],validate=True)
    helper=home/'media/helper/runtime.py'
    spec=importlib.util.spec_from_file_location('qwen_output_validation',helper)
    runtime=importlib.util.module_from_spec(spec);spec.loader.exec_module(runtime)
    runtime.validate_png(data,832,480)
    directory=root/'media/artifacts';directory.mkdir(parents=True,exist_ok=True)
    artifact=directory/(uuid.uuid4().hex+'.png')
    with artifact.open('xb') as stream:
        stream.write(data)
    receipt=dict(ready=True,profile=PROFILE_ID,artifact=str(artifact),sha256=hashlib.sha256(data).hexdigest(),
                 bytes=len(data),duration_ms=round((time.monotonic()-started)*1000),
                 precision='bf16',engine='vllm-omni-0.32.0',width=832,height=480,steps=30)
    atomic(root/'media/verified-qwen-batch.json',receipt)
    print(json.dumps(dict(event='completed',**receipt)),flush=True)


def main():
    parser=argparse.ArgumentParser()
    parser.add_argument('action',choices=['serve','generate'])
    parser.add_argument('--home',type=Path,required=True)
    parser.add_argument('--root',type=Path)
    parser.add_argument('--endpoint')
    parser.add_argument('--parent',type=int)
    parser.add_argument('--cap',type=int,required=True)
    parser.add_argument('--prompt')
    parser.add_argument('--seed',type=int,default=42)
    args=parser.parse_args()
    if sys.platform!='linux':raise ValueError('Native Qwen batching is Linux-only')
    home=args.home.resolve()
    if args.action=='serve':serve(home,args.parent,args.cap)
    else:generate(home,args.root.resolve(),args.endpoint,args.cap,args.prompt,args.seed)


if __name__=='__main__':
    main()
