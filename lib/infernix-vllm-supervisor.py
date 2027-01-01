"""One offline vLLM process group per node, leased through response completion."""

import argparse
import ctypes
import http.client
import json
import os
import queue
import re
import runpy
import select
import signal
import socket
import stat
import subprocess
import threading
from collections import deque
from concurrent.futures import Future
from contextlib import ExitStack, closing, suppress
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from time import monotonic, sleep

acquire_lock = runpy.run_path(str(Path(__file__).with_name("model-lock.py")))["acquire"]
OFFLINE = {"HF_HUB_OFFLINE": "1", "TRANSFORMERS_OFFLINE": "1", "VLLM_NO_USAGE_STATS": "1"}
HOST = "127.0.0.1"
BODY_LIMIT = 32 * 1024 * 1024


class Failure(Exception):
    def __init__(self, code, status=503):
        super().__init__(code)
        self.code = code
        self.status = status


def command(config, model):
    args = [
        config["vllmBin"], "serve", model["snapshotDir"],
        "--host", HOST, "--port", str(config["childPort"]),
        "--served-model-name", model["id"],
        "--max-model-len", str(model["maxModelLen"]),
        "--gpu-memory-utilization", str(model["gpuMemoryUtilization"]),
    ]
    if model.get("enforceEager"):
        args.append("--enforce-eager")
    if model.get("quantization"):
        args.extend(["--quantization", model["quantization"]])
    for key, flag in (("limitMmPerPrompt", "--limit-mm-per-prompt"), ("mmProcessorKwargs", "--mm-processor-kwargs")):
        if model.get(key) is not None:
            args.extend([flag, json.dumps(model[key], separators=(",", ":"))])
    if model.get("toolCallParser"):
        args.extend(["--enable-auto-tool-choice", "--tool-call-parser", model["toolCallParser"]])
    return args + model.get("extraArgs", [])


def check_snapshot(model):
    root = Path(model["snapshotDir"])
    marker = root / "COMPLETE.json"
    try:
        if not root.is_absolute() or ".." in root.parts or root == root.parent:
            raise ValueError("invalid snapshot path")
        if any(not stat.S_ISDIR(p.lstat().st_mode) for p in reversed(marker.parents)):
            raise ValueError("snapshot path contains a symlink")
        if not stat.S_ISREG(marker.lstat().st_mode):
            raise ValueError("invalid completion marker")
        # The publisher verifies the file digests before its atomic rename.
        # Under the shared lock, admit only that exact pinned revision.
        manifest = model.get("manifest")
        if (
            not isinstance(manifest, dict)
            or manifest.get("schemaVersion") != 1
            or not manifest.get("repo")
            or manifest.get("modelId") != root.parent.name
            or manifest.get("rev") != root.name
            or not re.fullmatch("[0-9a-f]{40}", root.name)
            or not manifest.get("files")
            or json.loads(marker.read_bytes()) != manifest
        ):
            raise ValueError("snapshot pins differ")
        for entry in manifest["files"]:
            path = root / entry["file"]
            if not path.is_relative_to(root) or ".." in path.parts or not re.fullmatch("[0-9a-f]{64}", entry["sha256"]):
                raise ValueError("invalid file pin")
            if any(not stat.S_ISDIR(p.lstat().st_mode) for p in path.parents if p.is_relative_to(root)):
                raise ValueError("invalid snapshot directory")
            info = path.lstat()
            if not stat.S_ISREG(info.st_mode) or info.st_size != entry["sizeBytes"]:
                raise ValueError("snapshot file missing or changed")
    except (OSError, ValueError, KeyError, TypeError) as error:
        raise Failure("model_not_provisioned") from error


def _adopted_children():
    try:
        children = Path("/proc/thread-self/children").read_text()
    except (FileNotFoundError, PermissionError):
        # Kernels without CONFIG_PROC_CHILDREN still support waitid. Only
        # signal our own live children; leave reaping to Worker.reaped().
        with os.scandir("/proc") as entries:
            for entry in entries:
                if entry.name.isdecimal():
                    pid = int(entry.name)
                    with suppress(ChildProcessError):
                        if os.waitid(os.P_PID, pid, os.WEXITED | os.WNOHANG | os.WNOWAIT) is None:
                            yield pid
    else:
        yield from map(int, children.split())


class Worker:
    def __init__(self, config, model):
        self.model = model
        self.port = config["childPort"]
        self.inflight = {}
        self.clients = select.poll()
        self.ready = False
        self.cancel_probe = threading.Event()
        self.deadline = monotonic() + model.get("startupTimeoutSeconds", 240)
        self.term_at = self.kill_at = None
        self.failure = None
        with ExitStack() as locks:
            fds = []
            try:
                for key in ("gpuLockPath", "modelLockPath"):
                    fd = acquire_lock(config[key], shared=True)
                    locks.callback(os.close, fd)
                    fds.append(fd)
            except (OSError, ValueError) as error:
                raise Failure("gpu_unavailable") from error
            check_snapshot(model)
            # Never mistake an already listening server for our new child.
            with socket.socket() as probe:
                probe.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                probe.bind((HOST, self.port))
            self.process = subprocess.Popen(
                command(config, model), start_new_session=True, pass_fds=fds, env=os.environ | OFFLINE,
            )
            # The supervisor keeps both descriptors even if the group leader
            # exits before the engine workers or they close inherited FDs.
            self.locks = locks.pop_all()

    def probe(self, events):
        # A socket timeout bounds inactivity, not the total time to read HTTP
        # headers. Only the lifecycle owner may decide whether we met the deadline.
        while not self.cancel_probe.is_set():
            try:
                with closing(http.client.HTTPConnection(HOST, self.port, timeout=1)) as conn:
                    conn.request("GET", "/health")
                    with conn.getresponse() as response:
                        if response.status == 200:
                            events.put(("ready", self, None))
                            return
            except (OSError, http.client.HTTPException):
                pass
            self.cancel_probe.wait(0.05)

    def cancel_disconnected(self):
        # Wake blocked upstream reads even when vLLM isn't emitting tokens.
        # Only the handler's finally block releases the reservation.
        for fd, _ in self.clients.poll(0):
            with suppress(OSError):
                self.inflight[fd].shutdown(socket.SHUT_RDWR)

    def stop(self, deadline, *, drain=False, failure=None):
        self.cancel_probe.set()
        now = monotonic()
        budget = max(0, deadline - now)
        self.term_at = now + (budget * 0.5 if drain else 0)
        self.kill_at = deadline - min(0.25, budget * 0.25)
        self.failure = failure

    def signal_group(self, sig):
        if self.process.returncode is None:
            with suppress(ProcessLookupError):
                os.killpg(self.process.pid, sig)
        else:
            # setsid() workers escape killpg but are reparented to this thread.
            # No other subprocess runs here. Unreaped PIDs cannot be recycled.
            for pid in _adopted_children():
                with suppress(ProcessLookupError):
                    os.kill(pid, sig)

    def reaped(self):
        if self.process.poll() is not None:
            # After reaping the leader, wait for *all* adopted descendants.
            # ECHILD, not the disappearance of the original PGID, proves exit.
            try:
                while os.waitpid(-1, os.WNOHANG)[0]:
                    pass
            except ChildProcessError:
                self.locks.close()
                return True
        now = monotonic()
        if self.term_at is not None and (not self.inflight or now >= self.term_at or self.process.returncode is not None):
            self.signal_group(signal.SIGTERM)
            self.kill_at = min(self.kill_at, now + 2)
            self.term_at = None
        if now >= self.kill_at:
            self.signal_group(signal.SIGKILL)
        return False


class Supervisor:
    """The main thread alone changes state. HTTP threads return leases by identity."""

    def __init__(self, config):
        self.config = config
        self.timeout = config.get("unloadTimeoutSeconds", 15)
        self.models = {}
        for model in config["models"]:
            for name in [model["id"], *model.get("aliases", [])]:
                if not name or name in self.models:
                    raise ValueError(f"invalid or repeated model name: {name!r}")
                self.models[name] = model
        self.events = queue.SimpleQueue()
        self.pending = deque()
        self.unloads = deque()
        self.worker = None
        self.closing = False

    def call(self, action, arg=None):
        result = Future()
        self.events.put((action, arg, result))
        return result.result()

    def shutdown(self, *_):
        # CPython SimpleQueue.put is reentrant, including from a signal handler.
        self.events.put(("shutdown", None, None))

    def reject(self, code, model=None):
        while self.pending and (model is None or self.pending[0][0] is model):
            self.pending.popleft()[1].set_exception(Failure(code))

    def handle(self, action, arg, result):
        worker = self.worker
        if action == "health":
            state = "idle"
            if worker:
                switching = self.pending and self.pending[0][0] is not worker.model
                state = "ready" if worker.ready else "starting"
                if switching or worker.kill_at is not None:
                    state = "unloading"
            result.set_result(dict(status="ok", active_model=worker.model["id"] if worker else None, state=state))
        elif action == "ready":
            if arg is worker and worker.kill_at is None and monotonic() < worker.deadline:
                worker.ready = True
        elif action == "release":
            owner, fd = arg
            if owner is worker:
                worker.clients.unregister(fd)
                del worker.inflight[fd]
                worker.deadline = monotonic() + worker.model.get("ttlSeconds", 120)
        elif action == "reserve":
            model, fd, require_resident = arg
            # A warm-only request must be first in the queue for the very
            # next advance(), which pins its socket before checking the TTL.
            if require_resident and (
                not worker or worker.model is not model or not worker.ready
                or worker.kill_at is not None or self.pending
            ):
                result.set_exception(Failure("gpu_unavailable"))
            elif self.unloads or self.closing:
                result.set_exception(Failure("unloading"))
            elif model is None and not worker:
                result.set_exception(Failure("model_required", 400))
            elif model is None and (worker.kill_at is not None or self.pending):
                result.set_exception(Failure("child_unavailable"))
            else:
                self.pending.append((model or worker.model, result, fd))
        else:  # explicit unload or supervisor shutdown, including during startup
            self.closing |= action == "shutdown"
            self.reject("unloading")
            if not worker:
                if result:
                    result.set_result(dict(unloaded=False, previous_model=None))
                return
            if worker.kill_at is None:
                worker.stop(arg if result else monotonic() + self.timeout, drain=True)
            if result:
                self.unloads.append((arg, result))

    def advance(self):
        worker = self.worker
        if not worker:
            if not self.pending:
                return None
            model = self.pending[0][0]
            try:
                self.worker = worker = Worker(self.config, model)
            except (Failure, OSError) as error:
                self.reject(error.code if isinstance(error, Failure) else "startup_failed", model)
                return 0
            threading.Thread(target=worker.probe, args=(self.events,), daemon=True).start()

        if worker.inflight:
            worker.cancel_disconnected()
        if worker.kill_at is not None:
            if worker.reaped():
                self.worker = None
                if worker.failure:
                    self.reject(worker.failure, worker.model)
                for _, result in self.unloads:
                    result.set_result(dict(unloaded=True, previous_model=worker.model["id"]))
                self.unloads.clear()
                return 0
            while self.unloads and monotonic() >= self.unloads[0][0]:
                self.unloads.popleft()[1].set_exception(Failure("unload_timeout"))
            return 0.01

        if worker.process.poll() is not None:
            worker.stop(monotonic() + self.timeout, failure="child_exited")
            return 0
        if not worker.ready:
            if monotonic() >= worker.deadline:
                worker.stop(monotonic() + self.timeout, failure="startup_timeout")
                return 0
            return min(0.05, max(0, worker.deadline - monotonic()))

        # FIFO: once a switch queues, newer hits cannot starve the drain. Pin
        # the connection here so a slow handler cannot dial a replacement child.
        if self.pending and self.pending[0][0] is worker.model:
            _, result, fd = self.pending.popleft()
            conn = http.client.HTTPConnection(HOST, worker.port, timeout=0.25)
            try:
                conn.connect()
                conn.sock.settimeout(600)
                conn.auto_open = False
            except OSError:
                conn.close()
                result.set_exception(Failure("child_unavailable"))
            else:
                worker.clients.register(fd, select.POLLRDHUP)
                worker.inflight[fd] = conn.sock
                result.set_result((worker, conn))
            return 0
        if not worker.inflight and (self.pending or monotonic() >= worker.deadline):
            worker.stop(monotonic() + self.timeout)
            return 0
        return 0.1

    def run(self):
        timeout = None
        while not self.closing or self.worker:
            try:
                # SIGTERM can interrupt an HTTP thread instead of waking this
                # one. Bound the idle wait so Python runs the signal handler.
                self.handle(*self.events.get(timeout=1 if timeout is None else timeout))
            except queue.Empty:
                pass
            timeout = self.advance()


HOP_HEADERS = {"connection", "keep-alive", "proxy-authenticate", "proxy-authorization",
               "proxy-connection", "te", "trailer", "transfer-encoding", "upgrade", "content-length", "host",
               "x-infernix-require-resident"}


def forwarded(headers):
    skip = HOP_HEADERS.union(token.strip().lower() for token in headers.get("Connection", "").split(","))
    return [(key, value) for key, value in headers.items() if key.lower() not in skip]


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    timeout = 60

    def respond(self, status, payload):
        body = json.dumps(payload, separators=(",", ":")).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        if status == 503:
            self.send_header("X-Should-Retry", "false")
        self.end_headers()
        self.wfile.write(body)

    def read_body(self):
        path = self.path.partition("?")[0]
        limit = 2 * 1024 * 1024 if path in ("/v1/embeddings", "/v1/rerank") else BODY_LIMIT
        if path == "/v1/chat/completions":
            # The public proxy caps the original JSON before nesting grammar.
            limit += len(b'"structured_outputs":{}')
        try:
            if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
                body = bytearray()
                while True:
                    size = int(self.rfile.readline(1024).split(b";", 1)[0], 16)
                    if size < 0 or len(body) + size > limit:
                        raise Failure("invalid_body_size", 413)
                    if not size:
                        return body
                    body.extend(self.rfile.read(size))
                    if self.rfile.read(2) != b"\r\n":
                        raise ValueError
            size = int(self.headers.get("Content-Length", "0"))
            if not 0 <= size <= limit:
                raise Failure("invalid_body_size", 413)
            body = self.rfile.read(size)
            if len(body) != size:
                raise ValueError
            return body
        except ValueError as error:
            raise Failure("invalid_body", 400) from error

    def proxy(self, supervisor):
        body = self.read_body()
        model = None
        if body:
            try:
                data = json.loads(body)
            except (ValueError, RecursionError) as error:
                raise Failure("invalid_json", 400) from error
            if not isinstance(data, dict):
                raise Failure("invalid_json", 400)
            if "model" in data:
                name = data["model"]
                if not isinstance(name, str) or name not in supervisor.models:
                    raise Failure("model_not_found", 404)
                model = supervisor.models[name]
                if name != model["id"]:
                    data["model"] = model["id"]
                    body = json.dumps(data, separators=(",", ":"), ensure_ascii=False).encode()
            del data
        fd = self.connection.fileno()
        require_resident = self.headers.get("X-Infernix-Require-Resident") == "true"
        worker, conn = supervisor.call("reserve", (model, fd, require_resident))
        sent = False
        try:
            conn.request(self.command, self.path, body or None, dict(forwarded(self.headers)))
            with conn.getresponse() as response:
                stream = response.headers.get_content_type() == "text/event-stream"
                if not stream:
                    payload = response.read()
                self.send_response_only(response.status, response.reason)
                for key, value in forwarded(response.headers):
                    self.send_header(key, value)
                chunked = stream and self.request_version == "HTTP/1.1"
                if chunked:
                    self.send_header("Transfer-Encoding", "chunked")
                elif not stream:
                    self.send_header("Content-Length", str(len(payload)))
                self.send_header("Connection", "close")
                sent = True
                self.end_headers()
                if stream:
                    while chunk := response.read1(65536):
                        if chunked:
                            self.wfile.write(b"%x\r\n" % len(chunk))
                        self.wfile.write(chunk)
                        if chunked:
                            self.wfile.write(b"\r\n")
                    # Never frame a truncated upstream response as complete.
                    if chunked and not response.length:
                        self.wfile.write(b"0\r\n\r\n")
                else:
                    self.wfile.write(payload)
        except (OSError, http.client.HTTPException) as error:
            if not sent:
                raise Failure("upstream_error", 502) from error
        finally:
            conn.close()
            supervisor.events.put(("release", (worker, fd), None))

    def dispatch(self):
        self.close_connection = True
        supervisor = self.server.supervisor
        path = self.path.partition("?")[0]
        try:
            if self.command == "GET" and path == "/health":
                self.respond(200, supervisor.call("health"))
            elif self.command == "GET" and path == "/v1/models":
                models = [dict(id=m["id"], object="model", created=0, owned_by="infernix",
                               infernix_aliases=m.get("aliases", []))
                          for m in supervisor.config["models"]]
                self.respond(200, dict(object="list", data=models))
            elif self.command == "POST" and path == "/internal/unload":
                self.respond(200, supervisor.call("unload", monotonic() + supervisor.timeout))
            elif path.startswith("/v1/"):
                self.proxy(supervisor)
            else:
                raise Failure("not_found", 404)
        except Failure as error:
            self.respond(error.status, dict(error=dict(message=error.code, type=error.code, code=error.code)))

    do_GET = do_POST = do_DELETE = do_PUT = do_PATCH = dispatch


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", required=True, type=Path)
    config = json.loads(parser.parse_args().config.read_bytes())
    supervisor = Supervisor(config)
    # Linux: adopt and reap vLLM workers even if their parent crashes.
    if ctypes.CDLL(None, use_errno=True).prctl(36, 1, 0, 0, 0) != 0:  # PR_SET_CHILD_SUBREAPER
        raise OSError(ctypes.get_errno(), "could not become a child subreaper")
    signal.signal(signal.SIGTERM, supervisor.shutdown)
    signal.signal(signal.SIGINT, supervisor.shutdown)
    address = (config.get("listenAddress", HOST), config.get("port", 18014))

    class Server(ThreadingHTTPServer):
        address_family = socket.AF_INET6 if ":" in address[0] else socket.AF_INET

    with Server(address, Handler) as server:
        server.supervisor = supervisor
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            supervisor.run()
        finally:
            if supervisor.worker:
                supervisor.worker.stop(monotonic())
                while not supervisor.worker.reaped():
                    sleep(0.01)


if __name__ == "__main__":
    main()
