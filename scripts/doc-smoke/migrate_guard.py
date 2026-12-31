"""Black-box CLI guards for the current v4/v5 -> v6 migration contract."""
import argparse
import json
import socket
import subprocess
import time
import urllib.request
from pathlib import Path

def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("binary")
    parser.add_argument("work")
    args = parser.parse_args()
    work = Path(args.work).resolve()
    work.mkdir(parents=True, exist_ok=False)
    checks = []
    def reject(label, source, target):
        result = subprocess.run([args.binary, "migrate", "--from", str(source), "--to", str(target)], capture_output=True, text=True, encoding="utf-8", timeout=30)
        (work / (label + ".log")).write_text(result.stdout + result.stderr, encoding="utf-8")
        assert result.returncode != 0, label
        checks.append(label)
    missing = work / "missing"
    reject("missing-source", missing, work / "target1")
    assert not missing.exists() and not (work / "target1").exists()
    occupied = work / "occupied"; occupied.mkdir(); (occupied / "sentinel").write_text("owned fixture")
    reject("existing-target", work, occupied)
    assert (occupied / "sentinel").read_text() == "owned fixture"
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0)); port = sock.getsockname()[1]
    source = work / "v6"
    with (work / "serve.log").open("w", encoding="utf-8") as log:
        child = subprocess.Popen([args.binary, "serve", "--storage", "disk", "--dir", str(source), "--port", str(port)], stdout=log, stderr=subprocess.STDOUT)
        try:
            opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
            for _ in range(60):
                if child.poll() is not None: raise RuntimeError("owned CLI exited before ready")
                try:
                    if opener.open(f"http://127.0.0.1:{port}/$/ping", timeout=1).status == 200: break
                except OSError: time.sleep(0.1)
            else: raise RuntimeError("owned CLI readiness timeout")
        finally:
            if child.poll() is None:
                child.terminate()
                try: child.wait(timeout=10)
                except subprocess.TimeoutExpired: child.kill(); child.wait(timeout=10)
    before = {p.relative_to(source): p.read_bytes() for p in source.rglob("*") if p.is_file()}
    reject("v6-source-rejected", source, work / "target3")
    assert before == {p.relative_to(source): p.read_bytes() for p in source.rglob("*") if p.is_file()}
    assert not (work / "target3").exists()
    proof = {"kind": "CLI-subprocess-black-box", "checks": checks, "sourceUnchanged": True, "ownedChildExited": True}
    (work / "proof.json").write_text(json.dumps(proof, indent=2), encoding="utf-8")
    print("[migrate-v6] 3/3 PASS", work / "proof.json")

if __name__ == "__main__": main()
