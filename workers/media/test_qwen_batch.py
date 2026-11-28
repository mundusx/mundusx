import base64
import concurrent.futures
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import importlib.util
import json
import os
from pathlib import Path
import struct
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import patch
import uuid
import zlib

spec=importlib.util.spec_from_file_location('qwen_batch',Path(__file__).with_name('qwen_batch.py'))
batch=importlib.util.module_from_spec(spec);spec.loader.exec_module(batch)


def png(color):
    def chunk(kind,data):
        return struct.pack('>I',len(data))+kind+data+struct.pack('>I',zlib.crc32(kind+data)&0xffffffff)
    return b'\x89PNG\r\n\x1a\n'+chunk(b'IHDR',struct.pack('>IIBBBBB',832,480,8,2,0,0,0))+chunk(b'IDAT',zlib.compress((b'\x00'+bytes(color)*832)*480))+chunk(b'IEND',b'')


@unittest.skipUnless(sys.platform=="linux","Linux-only native renderer")
class IsolationTests(unittest.TestCase):
    def test_five_requests_keep_distinct_prompts_seeds_and_artifacts(self):
        arrived=threading.Barrier(5)
        seen=[]
        class Handler(BaseHTTPRequestHandler):
            def log_message(self,*a):pass
            def do_POST(self):
                value=json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                seen.append(value)
                arrived.wait(timeout=4)
                i=int(value['prompt'].split('-')[-1])
                out=json.dumps({'data':[{'b64_json':base64.b64encode(png((i*40,80,90))).decode()}]}).encode()
                self.send_response(200);self.end_headers();self.wfile.write(out)
        server=ThreadingHTTPServer(('127.0.0.1',0),Handler)
        threading.Thread(target=server.serve_forever,daemon=True).start()
        try:
            with tempfile.TemporaryDirectory() as tmp:
                home=Path(tmp);endpoint=f'http://127.0.0.1:{server.server_port}'
                directory=home/'media/qwen-batch';directory.mkdir(parents=True)
                batch.atomic(directory/'active.json',dict(ready=True,endpoint=endpoint,pid=os.getpid(),start_ticks=batch.stamp(os.getpid())))
                helper=home/'media/helper';helper.mkdir()
                (helper/'runtime.py').write_text(Path(__file__).with_name('runtime.py').read_text())
                (helper/'contribution-policy.json').write_text(Path(__file__).with_name('contribution-policy.json').read_text())
                roots=[home/'media/concurrent-jobs'/str(uuid.uuid4()) for _ in range(5)]
                with patch.object(batch,'validate_config',return_value=({},home)),concurrent.futures.ThreadPoolExecutor(5) as executor:
                    list(executor.map(lambda i:batch.generate(home,roots[i],endpoint,80,f'prompt-{i}',i),range(5)))
                receipts=[batch.read(p/'media/verified-qwen-batch.json') for p in roots]
                self.assertEqual(len({r['sha256'] for r in receipts}),5)
                for i,receipt in enumerate(receipts):
                    self.assertEqual(hashlib.sha256(Path(receipt['artifact']).read_bytes()).hexdigest(),hashlib.sha256(png((i*40,80,90))).hexdigest())
                self.assertEqual({v['seed'] for v in seen},set(range(5)))
                self.assertTrue(all(v['model']=='/models/Qwen-Image' and v['num_inference_steps']==30 and v['n']==1 for v in seen))
        finally:
            server.shutdown();server.server_close()

    def test_foreign_endpoint_is_rejected_before_contact(self):
        with tempfile.TemporaryDirectory() as tmp:
            home=Path(tmp);batch.atomic(home/'media/qwen-batch/active.json',dict(ready=True,endpoint='http://127.0.0.1:1',pid=os.getpid(),start_ticks=batch.stamp(os.getpid())))
            with patch.object(batch,'validate_config',return_value=({},home)),patch.object(batch,'request') as request:
                with self.assertRaises(ValueError):batch.generate(home,home/'media/concurrent-jobs'/str(uuid.uuid4()),'https://example.com',80,'prompt',1)
                request.assert_not_called()


if __name__=='__main__':unittest.main()
