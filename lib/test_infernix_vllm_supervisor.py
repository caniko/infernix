"""Exercise the real supervisor, loopback HTTP, process groups and flock inodes."""

import fcntl
import hashlib
import http.client
import json
import os
import signal
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, suppress
from pathlib import Path


SUPERVISOR = Path(__file__).with_name("infernix-vllm-supervisor.py")
HOST = "127.0.0.1"
CHAT = "/v1/chat/completions"
UNLOAD = "/internal/unload"
FAKE = r'''
import json, os, signal, sys, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

root = Path(__file__).parent
args = sys.argv[1:]
name = args[args.index("--served-model-name") + 1]
port = int(args[args.index("--port") + 1])
assert args[0] == "serve" and Path(args[1]).is_dir()
if name == "stubborn":
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
if name in ("stubborn", "crash", "detached"):
    # Test both a group orphan without FDs and a new session retaining them.
    if not os.fork():
        if name == "detached":
            os.setsid()
        else:
            os.closerange(3, 1024)
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        (root / "worker").write_text(str(os.getpid()))
        time.sleep(20)
        os._exit(1)
    while not (root / "worker").exists():
        time.sleep(0.005)
with (root / "starts").open("a") as log:
    log.write(json.dumps(dict(pid=os.getpid(), pgid=os.getpgrp(), argv=args,
        env=[os.getenv(k) for k in ("HF_HUB_OFFLINE", "TRANSFORMERS_OFFLINE", "VLLM_NO_USAGE_STATS")])) + "\n")
if name == "crash":
    sys.exit(7)

class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def reply(self, status, data):
        body = json.dumps(data).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path == "/health" and name in ("trickle", "slow"):
            self.wfile.write(b"HTTP/1.1 200 OK\r\n")
            (root / "probing").touch()
            for _ in range(40):
                self.wfile.write(b"X-Pending: yes\r\n")
                time.sleep(0.05)
            self.wfile.write(b"\r\n")
        elif self.path == "/health" and name == "held" and not (root / "ready").exists():
            self.reply(503, {})
        else:
            self.reply(200, dict(path=self.path, served=name))

    def do_POST(self):
        data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if "image" in data:
            self.reply(200, dict(size=len(data["image"]), grammar=data["structured_outputs"]["grammar"]))
            return
        if not data.get("stream"):
            self.reply(200 if data["model"] == name else 404, dict(path=self.path, data=data, pid=os.getpid()))
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream; charset=utf-8")
        self.send_header("Transfer-Encoding", "chunked")
        self.send_header("X-Request-Id", "stream-id")
        self.end_headers()
        for chunk in (b"data: first\n\n", b"data: [DONE]\n\n"):
            self.wfile.write(b"%x\r\n" % len(chunk) + chunk + b"\r\n")
            while not (root / "finish").exists():
                time.sleep(0.005)
        self.wfile.write(b"0\r\n\r\n")

ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
'''


class SupervisorTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = root = Path(temp.name)
        self.locks = [root / "gpu.lock", root / "models.doty-lock"]
        for path in self.locks:
            path.touch()
        exe = root / "vllm"
        exe.write_text(f"#!{sys.executable}\n" + FAKE)
        exe.chmod(0o700)
        models = []
        for name in ("a", "b", "held", "slow", "trickle", "crash", "stubborn", "detached", "cold"):
            rev = "a" * 40
            directory = root / name / rev
            directory.mkdir(parents=True)
            manifest = dict(schemaVersion=1, repo="test/vision", rev=rev, modelId=name, files=[])
            for file in ("config.json", "model.safetensors"):
                data = file.encode()
                (directory / file).write_bytes(data)
                manifest["files"].append(dict(file=file, sizeBytes=len(data), sha256=hashlib.sha256(data).hexdigest()))
            if name != "cold":
                (directory / "COMPLETE.json").write_text(json.dumps(manifest))
            models.append(dict(id=name, snapshotDir=str(directory), manifest=manifest, maxModelLen=16384,
                               gpuMemoryUtilization=0.8, startupTimeoutSeconds=0.4 if name == "slow" else 5))
            if name in ("b", "stubborn"):
                models[-1]["ttlSeconds"] = 0.25
        models[0].update(aliases=["vision"], enforceEager=True, quantization="awq",
                         limitMmPerPrompt={"image": 2}, mmProcessorKwargs={"crop": False},
                         toolCallParser="hermes", extraArgs=["--dtype", "bfloat16"])
        self.models = models
        with socket.socket() as public, socket.socket() as child:
            public.bind((HOST, 0))
            child.bind((HOST, 0))
            self.port = public.getsockname()[1]
            self.child_port = child.getsockname()[1]
        config = root / "config.json"
        config.write_text(json.dumps(dict(
            models=models, vllmBin=str(exe), port=self.port, childPort=self.child_port,
            gpuLockPath=str(self.locks[0]), modelLockPath=str(self.locks[1]), unloadTimeoutSeconds=0.8,
        )))
        self.log = (root / "stderr").open("w+")
        self.addCleanup(self.log.close)
        self.process = subprocess.Popen(
            [sys.executable, SUPERVISOR, "--config", config], stderr=self.log,
            env=os.environ | dict(HF_HUB_OFFLINE="0", TRANSFORMERS_OFFLINE="0", VLLM_NO_USAGE_STATS="0"),
        )
        self.addCleanup(self.stop)
        self.wait_for(lambda: self.health()["state"] == "idle")

    def stop(self):
        if self.process.poll() is None:
            self.process.terminate()
        try:
            self.assertEqual(self.process.wait(timeout=3), 0)
            self.assert_released()
        except (AssertionError, subprocess.TimeoutExpired):
            if self.process.poll() is None:
                self.process.kill()
                self.process.wait()
            for row in self.starts():
                if row["pid"] == row["pgid"]:
                    with suppress(ProcessLookupError):
                        os.killpg(row["pid"], signal.SIGKILL)
            if (self.root / "worker").exists():
                with suppress(ProcessLookupError):
                    os.kill(int((self.root / "worker").read_text()), signal.SIGKILL)
            raise

    def starts(self):
        path = self.root / "starts"
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []

    def wait_for(self, condition):
        deadline = time.monotonic() + 4
        while time.monotonic() < deadline:
            with suppress(ConnectionRefusedError):
                if condition():
                    return
            if self.process.poll() is not None:
                break
            time.sleep(0.01)
        self.log.seek(0)
        self.fail(f"condition not met: {self.log.read()}")

    def request(self, method, path, data=None):
        with closing(http.client.HTTPConnection(HOST, self.port, timeout=6)) as conn:
            conn.request(method, path, json.dumps(data) if data is not None else None,
                         {"Content-Type": "application/json"})
            with conn.getresponse() as response:
                return response.status, json.loads(response.read())

    def post(self, name):
        return self.request("POST", CHAT, {"model": name})

    def health(self):
        status, data = self.request("GET", "/health")
        self.assertEqual(status, 200)
        return data

    def stream(self, name):
        conn = http.client.HTTPConnection(HOST, self.port, timeout=3)
        self.addCleanup(conn.close)
        conn.request("POST", CHAT, json.dumps(dict(model=name, stream=True)))
        response = conn.getresponse()
        self.addCleanup(response.close)
        self.assertEqual(response.status, 200)
        self.assertEqual(response.getheader("X-Request-Id"), "stream-id")
        self.assertEqual(response.readline(), b"data: first\n")
        return response

    def assert_released(self):
        for row in self.starts():
            self.assertEqual(row["pgid"], row["pid"])
            with self.assertRaises(ProcessLookupError):
                os.killpg(row["pgid"], 0)
        if (self.root / "worker").exists():
            with self.assertRaises(ProcessLookupError):
                os.kill(int((self.root / "worker").read_text()), 0)
        for path in self.locks:
            with path.open() as lock:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)

    def test_discovery_alias_command_and_proxy(self):
        self.assertEqual(self.health(), dict(status="ok", state="idle", active_model=None))
        status, result = self.request("GET", "/v1/models")
        self.assertEqual((status, result["object"]), (200, "list"))
        self.assertEqual([m["id"] for m in result["data"]], [m["id"] for m in self.models])
        self.assertEqual(result["data"][0]["infernix_aliases"], ["vision"])
        self.assertEqual(self.post("unknown")[0], 404)
        self.assertEqual(self.starts(), [])
        path = "/v1/embeddings?encoding=float"
        status, response = self.request("POST", path, dict(model="vision", input="hello"))
        self.assertEqual((status, response["data"], response["path"]), (200, dict(model="a", input="hello"), path))
        self.assertEqual(self.health(), dict(status="ok", state="ready", active_model="a"))
        self.assertEqual(self.request("GET", "/v1/info"), (200, dict(path="/v1/info", served="a")))
        self.assertEqual(self.post("a")[1]["pid"], response["pid"])
        start, = self.starts()
        self.assertEqual(start["env"], ["1", "1", "1"])
        self.assertEqual(start["argv"], [
            "serve", self.models[0]["snapshotDir"], "--host", HOST, "--port", str(self.child_port),
            "--served-model-name", "a", "--max-model-len", "16384", "--gpu-memory-utilization", "0.8",
            "--enforce-eager", "--quantization", "awq", "--limit-mm-per-prompt", '{"image":2}',
            "--mm-processor-kwargs", '{"crop":false}', "--enable-auto-tool-choice", "--tool-call-parser", "hermes",
            "--dtype", "bfloat16",
        ])

    def test_vector_limits_before_reservation(self):
        for path in ("/v1/embeddings?encoding=float", "/v1/rerank"):
            for chunked in (False, True):
                with closing(http.client.HTTPConnection(HOST, self.port, timeout=3)) as conn:
                    if chunked:
                        conn.request("POST", path, headers={"Transfer-Encoding": "chunked"})
                        conn.send(b"200001\r\n")
                    else:
                        conn.request("POST", path, headers={"Content-Length": str(3 << 20)})
                    with conn.getresponse() as response:
                        self.assertEqual(response.status, 413)
        self.assertEqual(self.starts(), [])

    def test_simultaneous_cold_start(self):
        with ThreadPoolExecutor(5) as pool:
            requests = [pool.submit(self.post, "held") for _ in range(5)]
            self.wait_for(lambda: self.starts())
            self.assertEqual(self.health()["state"], "starting")
            (self.root / "ready").touch()
            self.assertEqual({f.result()[1]["pid"] for f in requests}, {self.starts()[0]["pid"]})
        self.assertEqual(len(self.starts()), 1)

    def test_switch_waits_for_stream_and_evicts_previous_group(self):
        response = self.stream("a")
        previous = self.starts()[0]["pgid"]
        with ThreadPoolExecutor(1) as pool:
            switch = pool.submit(self.post, "b")
            self.wait_for(lambda: self.health()["state"] == "unloading")
            self.assertFalse(switch.done())
            self.assertEqual(self.health()["active_model"], "a")
            (self.root / "finish").touch()
            self.assertEqual(response.read(), b"\ndata: [DONE]\n\n")
            self.assertEqual(switch.result()[1]["data"], dict(model="b"))
        with self.assertRaises(ProcessLookupError):
            os.killpg(previous, 0)

    def test_ttl_starts_at_last_stream_completion(self):
        response = self.stream("b")
        time.sleep(0.4)  # Hold the stream beyond a full idle TTL.
        self.assertEqual(self.post("b")[1]["pid"], self.starts()[0]["pid"])
        (self.root / "finish").touch()
        self.assertIn(b"[DONE]", response.read())
        self.assertEqual(self.health()["state"], "ready")
        self.wait_for(lambda: self.health()["state"] == "idle")
        self.assert_released()
        self.assertEqual(self.post("b")[0], 200)
        self.assertEqual(len(self.starts()), 2)

    def test_warm_dispatch_cannot_start_a_worker_after_ttl_or_switch_models(self):
        def warm(name):
            with closing(http.client.HTTPConnection(HOST, self.port, timeout=3)) as conn:
                conn.request("POST", CHAT, json.dumps({"model": name}), {"X-Infernix-Require-Resident": "true"})
                with conn.getresponse() as response:
                    return response.status, response.getheader("X-Should-Retry"), json.loads(response.read())

        pid = self.post("a")[1]["pid"]
        self.assertEqual(warm("vision")[2]["pid"], pid)
        self.assertEqual(warm("b")[:2], (503, "false"))
        self.assertEqual(self.health()["active_model"], "a")
        self.assertEqual(self.post("b")[0], 200)
        self.wait_for(lambda: self.health()["state"] == "idle")
        status, retry, data = warm("b")
        self.assertEqual((status, retry, data["error"]["code"]), (503, "false", "gpu_unavailable"))
        self.assertEqual(self.health()["state"], "idle")
        self.assertEqual(len(self.starts()), 2)

    def test_accepts_grammar_wrapper_on_full_size_chat(self):
        original = b'{"model":"a","grammar":"x","image":""}'
        size = (32 << 20) - len(original)
        body = b'{"model":"a","structured_outputs":{"grammar":"x"},"image":"' + b"A" * size + b'"}'
        with closing(http.client.HTTPConnection(HOST, self.port, timeout=6)) as conn:
            conn.request("POST", CHAT + "?stream=false", body)
            with conn.getresponse() as response:
                self.assertEqual(response.status, 200)
                self.assertEqual(json.loads(response.read()), {"size": size, "grammar": "x"})
        with closing(http.client.HTTPConnection(HOST, self.port, timeout=3)) as conn:
            conn.request("POST", CHAT, headers={"Content-Length": str(len(body) + 1)})
            with conn.getresponse() as response:
                self.assertEqual(response.status, 413)

    def test_request_during_idle_eviction_waits_for_exit(self):
        previous = self.post("stubborn")[1]["pid"]
        self.wait_for(lambda: self.health()["state"] == "unloading")
        status, response = self.post("vision")
        self.assertEqual((status, response["data"]["model"]), (200, "a"))
        with self.assertRaises(ProcessLookupError):
            os.killpg(previous, 0)

    def test_disconnect_releases_silent_stream(self):
        response = self.stream("b")
        response.close()
        self.wait_for(lambda: self.health()["state"] == "idle")
        self.assert_released()

    def test_unload_drains_and_releases_both_locks(self):
        response = self.stream("a")
        for path in self.locks:
            with path.open() as lock:
                fcntl.flock(lock, fcntl.LOCK_SH | fcntl.LOCK_NB)
                with self.assertRaises(BlockingIOError):
                    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        with ThreadPoolExecutor(1) as pool:
            unload = pool.submit(self.request, "POST", UNLOAD)
            self.wait_for(lambda: self.health()["state"] == "unloading")
            self.assertEqual(self.post("b")[0], 503)
            (self.root / "finish").touch()
            self.assertIn(b"[DONE]", response.read())
            self.assertEqual(unload.result(), (200, dict(unloaded=True, previous_model="a")))
        self.assert_released()
        self.assertEqual(self.request("POST", UNLOAD), (200, dict(unloaded=False, previous_model=None)))

    def test_unload_cancels_startup(self):
        with ThreadPoolExecutor(1) as pool:
            loading = pool.submit(self.post, "trickle")
            self.wait_for(lambda: (self.root / "probing").exists())
            start = time.monotonic()
            self.assertEqual(self.request("POST", UNLOAD), (200, dict(unloaded=True, previous_model="trickle")))
            self.assertLess(time.monotonic() - start, 0.8)
            self.assertEqual(loading.result()[0], 503)
        self.assert_released()

    def test_exclusive_owners_block_launch(self):
        for path in self.locks:
            with path.open() as lock:
                fcntl.flock(lock, fcntl.LOCK_EX)
                status, body = self.post("a")
                self.assertEqual((status, body["error"]["code"]), (503, "gpu_unavailable"))
            self.assert_released()
        self.assertEqual(self.starts(), [])

    def test_requires_matching_regular_marker(self):
        model = self.models[-1]
        marker = Path(model["snapshotDir"]) / "COMPLETE.json"
        for case in ("missing", "symlink", "wrong pins", "wrong digest", "missing weight"):
            if case == "symlink":
                marker.symlink_to(Path(self.models[0]["snapshotDir"]) / "COMPLETE.json")
            if case == "wrong pins":
                marker.unlink()
                marker.write_text("{}")
            if case == "wrong digest":
                pins = json.loads(json.dumps(model["manifest"]))
                pins["files"][0]["sha256"] = "0" * 64
                marker.write_text(json.dumps(pins))
            if case == "missing weight":
                marker.write_text(json.dumps(model["manifest"]))
                (marker.parent / "model.safetensors").unlink()
            status, body = self.post("cold")
            self.assertEqual((status, body["error"]["code"]), (503, "model_not_provisioned"))
            self.assert_released()
        self.assertEqual(self.starts(), [])
        (marker.parent / "model.safetensors").write_bytes(b"model.safetensors")
        self.assertEqual(self.post("cold")[0], 200)

    def test_startup_timeout_and_early_exit_with_orphan(self):
        for name, code in (("slow", "startup_timeout"), ("crash", "child_exited")):
            start = time.monotonic()
            status, body = self.post(name)
            if name == "slow":
                self.assertLess(time.monotonic() - start, 1.5)
            self.assertEqual((status, body["error"]["code"]), (503, code))
            self.assertEqual(self.health()["state"], "idle")
            self.assert_released()
        self.assertEqual(self.post("a")[0], 200)

    def test_unload_reaps_detached_worker_and_its_inherited_locks(self):
        self.assertEqual(self.post("detached")[0], 200)
        self.assertEqual(self.request("POST", UNLOAD), (200, dict(unloaded=True, previous_model="detached")))
        self.assert_released()

    def test_unload_forces_stalled_stream_and_stubborn_group(self):
        response = self.stream("stubborn")
        start = time.monotonic()
        self.assertEqual(self.request("POST", UNLOAD), (200, dict(unloaded=True, previous_model="stubborn")))
        self.assertLess(time.monotonic() - start, 0.8)
        with self.assertRaises(http.client.IncompleteRead):
            response.read()
        self.assert_released()

    def test_sigint_reaps_stubborn_group(self):
        self.assertEqual(self.post("stubborn")[0], 200)
        self.process.send_signal(signal.SIGINT)
        self.assertEqual(self.process.wait(timeout=2), 0)
        self.assert_released()

    def test_sigterm_during_startup(self):
        with ThreadPoolExecutor(1) as pool:
            loading = pool.submit(self.post, "held")
            self.wait_for(lambda: self.starts())
            self.process.terminate()
            self.assertEqual(self.process.wait(timeout=2), 0)
            with suppress(http.client.RemoteDisconnected, ConnectionResetError):
                self.assertEqual(loading.result()[0], 503)
        self.assert_released()


if __name__ == "__main__":
    unittest.main()
