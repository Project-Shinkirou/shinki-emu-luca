"""Test LUCA MovieStage using real granted OP/ED files and a bounded MVT fixture."""
import argparse
import functools
import http.server
from pathlib import Path
import shutil
import subprocess
import threading
from playwright.sync_api import sync_playwright

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('movies',type=Path)
args=parser.parse_args()
root=Path(__file__).resolve().parents[1]/'target/movie-probe'
for name in ('adapter.js','movie-check.js'):
    shutil.copyfile(Path(__file__).with_name(name),root/name)
subprocess.run(['ffmpeg','-v','error','-y','-f','lavfi','-i','color=red:size=128x72:rate=24:duration=1',
    '-f','lavfi','-i','sine=frequency=480:sample_rate=48000:duration=1','-c:v','libvpx-vp9',
    '-c:a','libvorbis',str(root/'short.webm')],check=True)
(root/'index.html').write_text('<input type=file multiple>')
handler=functools.partial(http.server.SimpleHTTPRequestHandler,directory=str(root))
with http.server.ThreadingHTTPServer(('127.0.0.1',0),handler) as server:
    threading.Thread(target=server.serve_forever,daemon=True).start()
    try:
        with sync_playwright() as pw:
            browser=pw.chromium.launch(channel='msedge',headless=False,args=['--mute-audio'])
            page=browser.new_page()
            page.on('console',lambda msg:print(msg.text[:450],flush=True))
            page.goto('http://127.0.0.1:%d/'%server.server_port)
            page.set_input_files('input',[(args.movies/f).resolve() for f in ['OP00.webm','RB_ED02_zc.webm','../image/BGMOVIE.PAK']])
            page.evaluate("""()=>{
              const w=window.worker=new Worker('movie-check.js',{type:'module'})
              w.onerror=e=>window.result=e.message||'Worker error'
              w.onmessage=({data})=>{
                console.log(JSON.stringify(data))
                if(data.error||data==='pass')window.result=data
              }
              w.postMessage([...document.querySelector('input').files])
            }""")
            page.wait_for_function('window.result',timeout=260000)
            result=page.evaluate('window.result')
            browser.close()
            if result!='pass': raise RuntimeError(result)
    finally:
        server.shutdown()
