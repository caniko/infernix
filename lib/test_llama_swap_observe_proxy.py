"""Loopback tests for the observed proxy. No model, GPU or system services required."""

import asyncio
import fcntl
import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch


spec = importlib.util.spec_from_file_location("observe", Path(__file__).with_name("llama-swap-observe-proxy.py"))
observe = importlib.util.module_from_spec(spec)
spec.loader.exec_module(observe)

LLAMA = "qwen4-atlas"
VLLM = "qwen3-vl-4b"
CHAT = "/v1/chat/completions"
GRAMMAR = 'root ::= "ok"'


class Backend:
    def __init__(self, model, events):
        self.model = model
        self.events = events
        self.active = None
        self.fail = set()
        self.body = None
        self.after_unload = None
        self.finish_stream = asyncio.Event()
        self.before_headers = None
        self.hold_residency = False
        self.drop_startup = False
        self.disconnected = asyncio.Event()
        self.expire_after_health = False

    async def handle(self, reader, writer):
        try:
            head = (await reader.readuntil(b"\r\n\r\n")).decode().split("\r\n")
            method, path, _ = head[0].split()
            headers = dict(line.split(": ", 1) for line in head[1:] if line)
            status = "200 OK"
            if path in self.fail:
                status, result = "503 Unavailable", {}
            elif path == "/v1/models":
                result = {"data": [{"id": self.model}, {"id": "common", "owner": self.model}]}
            elif self.model == LLAMA and path == "/running":
                result = {"running": [{"model": self.active, "state": "ready"}] if self.active else []}
            elif self.model == VLLM and path == "/health":
                result = {"status": "ok", "active_model": self.active, "state": "ready" if self.active else "idle"}
                if self.expire_after_health:
                    self.active = None
            elif headers.get("X-Infernix-Require-Resident") == "true" and self.active is None:
                status = "503 Service Unavailable"
                result = {"error": {"code": "gpu_unavailable", "type": "gpu_unavailable"}}
            elif (method, path) == (("GET", "/unload") if self.model == LLAMA else ("POST", "/internal/unload")):
                self.events.append((self.model, "unload"))
                result = {"unloaded": bool(self.active), "previous_model": self.active}
                if not self.hold_residency:
                    self.active = None
                if self.after_unload:
                    self.after_unload()
            elif method == "POST" or path.startswith("/upstream/"):
                self.body = await reader.readexactly(int(headers["Content-Length"]))
                self.events.append((self.model, path))
                if self.drop_startup:
                    return
                if self.before_headers:
                    await self.before_headers()
                self.active = self.model
                if b'"stream": true' in self.body:
                    writer.write(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: one\n\n")
                    await writer.drain()
                    if b'"silent": true' in self.body:
                        await reader.read()
                        self.disconnected.set()
                        return
                    await self.finish_stream.wait()
                    writer.write(b"data: tw")
                    await writer.drain()
                    writer.write(b"o\n\ndata: [DONE]\n\n")
                    return
                result = {"served": self.model}
            else:
                status, result = "404 Not Found", {}
            body = json.dumps(result).encode()
            retry = "X-Should-Retry: false\r\n" if status.startswith("503") else ""
            writer.write(f"HTTP/1.1 {status}\r\n{retry}Content-Length: {len(body)}\r\n\r\n".encode() + body)
        finally:
            writer.close()


class ProxyTest(unittest.IsolatedAsyncioTestCase):
    async def listen(self, handler):
        server = await asyncio.start_server(handler, "127.0.0.1", 0)
        self.addAsyncCleanup(server.wait_closed)
        self.addCleanup(server.close)
        return server.sockets[0].getsockname()[1]

    async def asyncSetUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.hold = self.root / "gamemode"
        self.lock = self.root / "gpu.lock"
        self.lock.touch()
        self.used = self.root / "mem_info_vram_used"
        self.used.write_text("0")
        (self.root / "mem_info_vram_total").write_text(str(8 << 30))
        self.events = []
        self.llama = Backend(LLAMA, self.events)
        self.vllm = Backend(VLLM, self.events)
        self.llama_port = await self.listen(self.llama.handle)
        self.vllm_port = await self.listen(self.vllm.handle)
        self.config = {
            "vllmUpstream": f"http://127.0.0.1:{self.vllm_port}",
            "vllmModels": [VLLM, "qwen3-vl-8b"],
            "holdPaths": [str(self.hold)],
            "gpuLockPath": str(self.lock),
            "models": {
                model: {"aliases": [alias], "drm_sysfs_dir": str(self.root), "min_free_vram_mib": 4096}
                for model, alias in ((LLAMA, "atlas"), (VLLM, "vision"))
            },
        }
        await self.start_proxy()

    async def start_proxy(self, routes=None):
        gates = self.root / "gates.json"
        gates.write_text(json.dumps(self.config))
        self.proxy = observe.ObserveProxy(
            "127.0.0.1", 8013, "127.0.0.1", self.llama_port, self.root, self.root / "status.json",
            1500, 7, 1000000, observe.ModelGateTable(gates, routes),
        )
        self.port = await self.listen(self.proxy.handle_client)

    async def connect(self, method, path, body=b"", *, chunked=False):
        reader, writer = await asyncio.open_connection("127.0.0.1", self.port)
        self.addCleanup(writer.close)
        writer.write(f"{method} {path} HTTP/1.1\r\nHost: localhost\r\n".encode())
        if chunked:
            writer.write(b"Transfer-Encoding: chunked\r\n\r\n")
            for chunk in (body[:4], body[4:]):
                writer.write(f"{len(chunk):x}\r\n".encode() + chunk + b"\r\n")
            writer.write(b"0\r\n\r\n")
        else:
            writer.write(f"Content-Length: {len(body)}\r\n\r\n".encode())
            writer.write(body)
        await writer.drain()
        return reader, writer

    async def request(self, method, path, body=b"", **kwargs):
        async with asyncio.timeout(5):
            reader, _ = await self.connect(method, path, body, **kwargs)
            head, _, data = (await reader.read()).partition(b"\r\n\r\n")
            return int(head.split()[1]), head, json.loads(data) if data else None

    async def chat(self, model):
        return await self.request("POST", CHAT, json.dumps({"model": model}).encode())

    def assert_denied(self, response):
        status, headers, data = response
        self.assertEqual(status, 503)
        self.assertIn(b"X-Should-Retry: false", headers)
        self.assertEqual(data["error"]["code"], "gpu_unavailable")
        self.assertEqual(data["error"]["type"], "gpu_unavailable")

    async def test_switch_order_and_vllm_only_grammar(self):
        raw = json.dumps({"model": LLAMA, "grammar": GRAMMAR}, indent=2).encode()
        self.assertEqual((await self.request("POST", CHAT, raw))[0], 200)
        self.assertEqual(self.llama.body, raw)
        payload = {"model": VLLM, "grammar": GRAMMAR, "messages": [{"content": "ok"}]}
        result = await self.request("POST", CHAT + "?a=1", json.dumps(payload).encode(), chunked=True)
        self.assertEqual(result[2], {"served": VLLM})
        payload["structured_outputs"] = {"grammar": payload.pop("grammar")}
        self.assertEqual(json.loads(self.vllm.body), payload)
        self.assertEqual((await self.chat("atlas"))[2], {"served": LLAMA})
        self.assertEqual(self.events, [
            (LLAMA, CHAT), (LLAMA, "unload"), (VLLM, CHAT + "?a=1"), (VLLM, "unload"), (LLAMA, CHAT),
        ])

    async def test_vllm_grammar_is_moved_by_key_presence(self):
        for value in (None, "", 42):
            raw = json.dumps({"model": "vision", "grammar": value}).encode()
            self.assertEqual((await self.request("POST", CHAT, raw))[0], 200)
            self.assertEqual(json.loads(self.vllm.body), {"model": "vision", "structured_outputs": {"grammar": value}})

    async def test_alias_and_existing_structured_outputs_are_untouched(self):
        for path, extra in [(CHAT, {"structured_outputs": None}), ("/v1/completions", {}), ("/v1/embeddings", {})]:
            raw = json.dumps({"model": "vision", "grammar": GRAMMAR, **extra}).encode()
            self.assertEqual((await self.request("POST", path, raw))[0], 200)
            self.assertEqual(self.vllm.body, raw)

    async def test_short_paths_are_translated_only_for_vllm(self):
        for short, api in [("/completion", "/v1/completions"), ("/embedding", "/v1/embeddings"),
                           ("/rerank", "/v1/rerank")]:
            for model, path in [(VLLM, api), (LLAMA, short)]:
                body = json.dumps({"model": model, "grammar": GRAMMAR}).encode()
                response = await self.request("POST", short + "?x=y", body)
                self.assertEqual(response[0], 200)
                self.assertEqual(self.events[-1], (model, path + "?x=y"))

    async def test_supervisor_routes_inherit_model_gates(self):
        routes = json.dumps({
            "vllmUpstream": self.config["vllmUpstream"], "vllmModels": {VLLM: ["camera"]},
            "gpuLockPath": str(self.lock), "holdPaths": [str(self.hold)],
        })
        self.config = {"models": self.config["models"]}
        await self.start_proxy(routes)
        self.used.write_text(str(7 << 30))
        self.assert_denied(await self.chat("camera"))
        self.used.write_text("0")
        self.assertEqual((await self.chat("camera"))[2], {"served": VLLM})

    async def test_ungated_llama_alias_joins_ready_stream(self):
        routes = json.dumps({
            "vllmUpstream": self.config["vllmUpstream"], "vllmModels": {VLLM: ["vision"]},
            "llamaModels": {LLAMA: ["atlas"]}, "gpuLockPath": str(self.lock),
        })
        self.config = {}
        await self.start_proxy(routes)
        async with asyncio.timeout(5):
            body = json.dumps({"model": "atlas", "stream": True}).encode()
            stream, _ = await self.connect("POST", CHAT, body)
            self.addCleanup(self.llama.finish_stream.set)
            await stream.readuntil(b"one\n\n")
            for selector in ("atlas", LLAMA):
                self.assertEqual((await self.chat(selector))[2], {"served": LLAMA})
            self.assert_denied(await self.chat("vision"))
            self.assertEqual(self.events, [(LLAMA, CHAT)] * 3)
            self.llama.finish_stream.set()
            self.assertIn(b"[DONE]", await stream.read())

    async def test_gamemode_and_exclusive_gpu_lock_block_both_even_on_hit(self):
        for backend in (self.llama, self.vllm):
            backend.active = backend.model
            self.hold.touch()
            self.assert_denied(await self.chat(backend.model))
            self.hold.unlink()
            with self.lock.open() as lock:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                self.assert_denied(await self.chat(backend.model))
            backend.active = None
        self.assertEqual(self.events, [])

    async def test_vram_measured_after_exit_and_hold_rechecked(self):
        self.llama.active = LLAMA
        self.used.write_text(str(7 << 30))
        self.llama.after_unload = lambda: self.used.write_text("0")
        self.assertEqual((await self.chat(VLLM))[0], 200)
        self.used.write_text(str(7 << 30))
        self.assertEqual((await self.chat("vision"))[0], 200)  # resident
        self.assert_denied(await self.chat(LLAMA))
        self.assert_denied(await self.chat(VLLM))
        self.used.unlink()
        self.assert_denied(await self.chat(VLLM))
        self.used.write_text("0")
        self.vllm.active = "qwen3-vl-8b"
        self.vllm.after_unload = self.hold.touch
        self.assert_denied(await self.chat(VLLM))
        self.assertEqual(self.events[-1], (VLLM, "unload"))

    async def test_vllm_hit_expiring_during_dispatch_cannot_bypass_vram(self):
        self.used.write_text(str(7 << 30))
        self.vllm.active = VLLM
        self.vllm.expire_after_health = True
        self.assert_denied(await self.chat("vision"))
        self.assert_denied(await self.chat(VLLM))
        self.assertEqual(self.events, [])

    async def test_unverified_or_failed_eviction_never_forwards(self):
        self.vllm.fail.add("/health")
        self.assert_denied(await self.chat(LLAMA))
        self.vllm.fail.clear()
        self.vllm.active = VLLM
        self.vllm.fail.add("/internal/unload")
        self.assert_denied(await self.chat(LLAMA))
        self.vllm.fail.clear()
        self.vllm.hold_residency = True
        with patch.object(observe, "SWITCH_TIMEOUT", 0.1):
            self.assert_denied(await self.chat(LLAMA))
        self.assertIsNone(self.llama.body)

    async def test_lost_startup_requires_drain_even_if_status_looks_idle(self):
        self.vllm.drop_startup = True
        self.assertEqual((await self.chat(VLLM))[0], 502)
        self.assertEqual((await self.chat(LLAMA))[0], 200)
        self.assertEqual(self.events, [(VLLM, CHAT), (VLLM, "unload"), (LLAMA, CHAT)])

    async def test_discovery_deduplicates_and_tolerates_either_catalog_offline(self):
        async def catalog():
            status, _, result = await self.request("GET", "/v1/models")
            self.assertEqual(status, 200)
            return [item["id"] for item in result["data"]]

        self.assertEqual(await catalog(), [LLAMA, "common", VLLM])
        self.vllm.fail.add("/v1/models")
        self.assertEqual(await catalog(), [LLAMA, "common"])
        self.vllm.fail.clear()
        self.llama.fail.add("/v1/models")
        self.assertEqual(await catalog(), [VLLM, "common"])

    async def test_public_unload_both_methods_and_one_deadline(self):
        for method in ("GET", "POST"):
            self.llama.active, self.vllm.active = LLAMA, VLLM
            status, headers, _ = await self.request(method, "/unload")
            self.assertEqual(status, 200)
            self.assertIn(b"X-Infernix-Unloaded: both", headers)
            self.assertIsNone(self.llama.active)
            self.assertIsNone(self.vllm.active)
        self.llama.fail.add("/unload")
        self.vllm.active = VLLM
        self.assert_denied(await self.request("POST", "/unload"))
        self.assertIsNone(self.vllm.active)
        async with self.proxy.arbiter.mutex:
            with patch.object(observe, "URGENT_TIMEOUT", 0.05):
                self.assert_denied(await self.request("GET", "/unload"))

    async def test_reservation_covers_startup_and_sse_until_done(self):
        starting = asyncio.Event()
        ready = asyncio.Event()

        async def pause_start():
            starting.set()
            await ready.wait()

        self.vllm.before_headers = pause_start
        async with asyncio.timeout(5):
            stream, _ = await self.connect("POST", CHAT, json.dumps({"model": VLLM, "stream": True}).encode())
            self.addCleanup(ready.set)
            self.addCleanup(self.vllm.finish_stream.set)
            await starting.wait()
            self.assert_denied(await self.chat(LLAMA))
            ready.set()
            self.assertIn(b"data: one", await stream.readuntil(b"one\n\n"))
            with self.lock.open() as lock, self.assertRaises(BlockingIOError):
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            self.assert_denied(await self.chat(LLAMA))
            self.assert_denied(await self.request("GET", "/unload"))
            self.assertEqual(self.events, [(VLLM, CHAT)])
            self.vllm.finish_stream.set()
            self.assertEqual(await stream.read(), b"data: two\n\ndata: [DONE]\n\n")
        self.assertEqual((await self.chat(LLAMA))[0], 200)
        logs = next(self.root.glob("*.ndjson")).read_text()
        sse = next(row for row in map(json.loads, logs.splitlines()) if row["token_chunks"])
        self.assertEqual(sse["token_chunks"], 2)
        self.assertIsNotNone(sse["ttft_ms"])
        self.assertNotIn("data: one", logs)

    async def test_upstream_paths_reserve_llama_without_a_model_field(self):
        prefix = "/upstream/humanizer-12b/"
        for method, path, body in (
            ("POST", "completion", b'{"prompt":"hello"}'),
            ("POST", "tokenize", b'{"content":"hello"}'),
            ("GET", "health", b""),
        ):
            self.vllm.active = VLLM
            self.hold.touch()
            self.assert_denied(await self.request(method, prefix + path, body))
            self.assertEqual(self.vllm.active, VLLM)
            self.hold.unlink()
            self.assertEqual((await self.request(method, prefix + path, body))[0], 200)
            self.assertEqual(self.events[-2:], [(VLLM, "unload"), (LLAMA, prefix + path)])
            self.assertEqual(self.llama.body, body)
        self.assertEqual((await self.request("GET", "/upstream/vision/health"))[0], 400)

    async def test_hold_evicts_on_last_stream_release(self):
        async with asyncio.timeout(5):
            body = json.dumps({"model": VLLM, "stream": True}).encode()
            stream, _ = await self.connect("POST", CHAT, body)
            self.addCleanup(self.vllm.finish_stream.set)
            await stream.readuntil(b"one\n\n")
            self.assert_denied(await self.request("GET", "/upstream/humanizer-12b/health"))
            self.hold.touch()
            self.assert_denied(await self.request("GET", "/unload"))
            self.assertEqual(self.vllm.active, VLLM)
            self.vllm.finish_stream.set()
            self.assertIn(b"[DONE]", await stream.read())
            self.assertIsNone(self.vllm.active)
            self.assert_denied(await self.chat(VLLM))

    async def test_cancelled_llama_stream_stays_warm_but_drains_for_vllm(self):
        async with asyncio.timeout(5):
            body = json.dumps({"model": LLAMA, "stream": True, "silent": True}).encode()
            reader, writer = await self.connect("POST", CHAT, body)
            await reader.readuntil(b"one\n\n")
            writer.close()
            await self.llama.disconnected.wait()
            self.used.write_text(str(7 << 30))
            self.assertEqual((await self.chat(LLAMA))[0], 200)
            self.used.write_text("0")
            self.assertEqual((await self.chat(VLLM))[0], 200)
            self.assertEqual(self.events, [(LLAMA, CHAT), (LLAMA, CHAT), (LLAMA, "unload"), (VLLM, CHAT)])

    async def test_disconnect_cancels_silent_sse_and_allows_switch(self):
        async with asyncio.timeout(5):
            body = json.dumps({"model": VLLM, "stream": True, "silent": True}).encode()
            reader, writer = await self.connect("POST", CHAT, body)
            await reader.readuntil(b"one\n\n")
            writer.close()
            await self.vllm.disconnected.wait()
            self.assertEqual((await self.chat(LLAMA))[0], 200)
            self.assertEqual(self.events, [(VLLM, CHAT), (VLLM, "unload"), (LLAMA, CHAT)])

    async def test_vector_limits_before_reservation(self):
        for path in ("/v1/embeddings?encoding=float", "/v1/rerank", "/embedding", "/rerank"):
            for framing in (b"Content-Length: 3145728\r\n\r\n", b"Transfer-Encoding: chunked\r\n\r\n200001\r\n"):
                reader, writer = await asyncio.open_connection("127.0.0.1", self.port)
                self.addCleanup(writer.close)
                writer.write(f"POST {path} HTTP/1.1\r\nHost: localhost\r\n".encode() + framing)
                async with asyncio.timeout(2):
                    self.assertTrue((await reader.readline()).startswith(b"HTTP/1.1 413 "))
        self.assertEqual(self.events, [])
        raw = json.dumps({"model": "vision", "input": "hello"}).encode().ljust(2 << 20)
        self.assertEqual((await self.request("POST", "/v1/embeddings", raw, chunked=True))[0], 200)

    async def test_32_mib_multimodal_payload(self):
        asyncio.get_running_loop().slow_callback_duration = 2
        prefix = b'{"model":"qwen3-vl-4b","messages":[{"content":[{"image_url":{"url":"data:image/jpeg;base64,'
        # A literal non-BMP character widens CPython's entire decoded source.
        suffix = '"}},{"text":"\U00010000"}]}]}'.encode()
        padding = (32 << 20) - len(prefix) - len(suffix)
        raw = b"".join((prefix, b"A" * (padding - padding % 4), suffix, b" " * (padding % 4)))
        self.assertEqual((await self.request("POST", CHAT, raw))[0], 200)
        self.assertEqual(self.vllm.body, raw)

    async def test_disabled_preserves_llama_payload_and_legacy_admission(self):
        del self.config["vllmUpstream"]
        del self.config["models"][VLLM]
        await self.start_proxy()
        self.hold.touch()  # dual-only setting
        self.vllm.fail.update({"/health", "/v1/models"})
        raw = json.dumps({"model": VLLM, "grammar": GRAMMAR}).encode()
        self.assertEqual((await self.request("POST", CHAT, raw))[0], 200)
        self.assertEqual(self.llama.body, raw)
        self.assertEqual(self.events, [(LLAMA, CHAT)])
        self.used.write_text(str(7 << 30))
        # Legacy /running is synchronous; exercise it off the fake server's loop.
        check = self.proxy.gates.check
        self.assertIsNone(await asyncio.to_thread(check, LLAMA, "127.0.0.1", self.llama_port))
        self.llama.active = None
        self.assertIn("insufficient VRAM", await asyncio.to_thread(check, LLAMA, "127.0.0.1", self.llama_port))
