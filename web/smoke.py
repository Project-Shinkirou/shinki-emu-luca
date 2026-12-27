"""Exercise a real local RB directory through Manager Web, using an isolated journal."""
import argparse
import functools
import http.server
import shutil
import sys
import threading
from pathlib import Path
from playwright.sync_api import sync_playwright

repo = Path(__file__).resolve().parents[1]
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("game", type=Path)
parser.add_argument("--manager", type=Path, default=repo.parent / "ShinkiEMU")
parser.add_argument("--pkg", type=Path, required=True)
parser.add_argument("--shell", type=Path, help="Matching built Manager JS directory")
parser.add_argument("--channel", default="msedge")
args = parser.parse_args()
host = args.manager.resolve() / "Platforms/Web"
sys.path.insert(0, str(host))
import web

root = repo / ("target/browser-check-previous" if args.shell else "target/browser-check")
root.mkdir(parents=True, exist_ok=True)
for name in ("probe.js", "catalog.js", "worker.js", "core-loader.js", "gpu.js", "storage.js", "directory.js", "viewport.js"):
    shutil.copyfile((args.shell or host) / name, root / name)
shutil.copytree(args.pkg, root / "pkg", dirs_exist_ok=True)
(root / "index.html").write_text('<input type=file webkitdirectory><canvas width=960 height=540></canvas>')
shutil.copyfile(repo / "web/check.js", root / "check.js")
handler = functools.partial(http.server.SimpleHTTPRequestHandler, directory=str(root))
server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
url = "http://127.0.0.1:%d" % server.server_port
entry = web.package_core(repo, repo / "web/web.json", repo / "target/luca-web", root, url)
web.write_feed(root, [entry])
threading.Thread(target=server.serve_forever, daemon=True).start()

with sync_playwright() as pw:
    browser = pw.chromium.launch(channel=args.channel, headless=False,
        args=["--mute-audio", "--disable-background-timer-throttling", "--disable-renderer-backgrounding"])
    page = browser.new_page()
    page.on("console", lambda msg: print(msg.text[:400], flush=True))
    page.on("pageerror", lambda err: print(err, flush=True))
    for attempt in range(2):
        page.goto(url)
        page.set_input_files("input", args.game.resolve())
        page.evaluate("async () => (await import('./check.js')).start()")
        def wait(condition, timeout=120000):
            page.wait_for_function("window.failure || (" + condition + ")", timeout=timeout)
            failure = page.evaluate("window.failure")
            if failure:
                raise RuntimeError(failure)
        def shot(name):
            page.locator("canvas").screenshot(path=root / f"{attempt}-{name}.png")
        def key(code):
            page.evaluate("code => sendKey(code)", code)
            page.wait_for_timeout(1400)
        wait("window.started")
        page.wait_for_timeout(9000)
        wait("window.pcm")
        shot("title")
        page.evaluate("worker.postMessage({type:'pause',mask:1})")
        page.wait_for_timeout(350)
        page.evaluate("worker.postMessage({type:'pause',mask:0})")
        if not attempt:
            key(76)
            key(38)
            shot("language")
            key(13)
            key(13)
            wait("window.saved")
        else:
            assert page.evaluate("window.restored")
        key(13)
        page.wait_for_timeout(5000)
        shot("story")
        for n in range(4):
            key(13)
        shot("next")
        page.evaluate("worker.postMessage({type:'close'})")
        wait("window.finished", 20000)
        page.evaluate("window.writes")
    for attempt in range(2):
        if (root / f"{attempt}-story.png").read_bytes() == (root / f"{attempt}-next.png").read_bytes():
            raise RuntimeError("No change after advancing the story")
    browser.close()
server.shutdown()
