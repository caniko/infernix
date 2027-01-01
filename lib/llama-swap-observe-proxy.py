"""HTTP/SSE observation, admission and optional local vLLM arbitration.

Sits on the public llama-swap port in front of an internal loopback llama-swap
upstream, capturing BOTH direct `:8013` and load-balancer inference traffic
before model load or GPU-gate lock acquisition. Records strictly non-sensitive
timing metadata (boot_id, CLOCK_BOOTTIME ns, ingress/termination wall ms,
TTFT, streaming token inter-arrival gaps, queued cold-load flag) as daily
NDJSON plus a 1s liveness heartbeat JSON. Never logs prompts or completions.
"""

from __future__ import annotations

import argparse
import asyncio
import contextlib
import datetime
import fcntl
import http.client
import json
import os
import re
import signal
import sys
import tempfile
import time
import uuid
from pathlib import Path
from urllib.parse import unquote, urlsplit

INFERENCE_PATHS = (
    "/v1/chat/completions",
    "/v1/completions",
    "/v1/embeddings",
    "/v1/responses",
    "/v1/rerank",
    "/completion",
    "/embedding",
    "/rerank",
)

CLOCK_BOOTTIME = getattr(time, "CLOCK_BOOTTIME", time.CLOCK_MONOTONIC)
BODY_LIMIT = 32 * 1024 * 1024
SWITCH_TIMEOUT = 15
URGENT_TIMEOUT = 5
STARTUP_TIMEOUT = 240


def read_boot_id() -> str | None:
    try:
        raw = Path("/proc/sys/kernel/random/boot_id").read_text(encoding="utf-8").strip()
        return raw or None
    except OSError:
        return None


def boottime_ns() -> int:
    return time.clock_gettime_ns(CLOCK_BOOTTIME)


def wall_ms() -> int:
    return int(time.time() * 1000)


def is_inference_path(path: str) -> bool:
    clean = path.split("?", 1)[0]
    return clean in INFERENCE_PATHS


def classify_route(headers: dict[str, str], listen_port: int) -> str:
    explicit = headers.get("x-infernix-route", "").strip()
    if explicit:
        return explicit
    if "x-forwarded-for" in headers or "via" in headers:
        return "lb"
    return f"direct:{listen_port}"


def atomic_write_json(path: Path, payload: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(dir=path.parent, prefix=".status-", suffix=".tmp")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            json.dump(payload, handle, separators=(",", ":"))
            handle.write("\n")
            handle.flush()
        os.chmod(tmp_name, 0o644)
        os.replace(tmp_name, path)
    except Exception:
        try:
            os.unlink(tmp_name)
        except OSError:
            pass
        raise


def append_ndjson(log_dir: Path, payload: dict, retention_days: int, max_bytes: int) -> str:
    log_dir.mkdir(parents=True, exist_ok=True)
    day = datetime.datetime.now(datetime.UTC).strftime("%Y-%m-%d")
    filename = f"proxy-ingress-{day}.ndjson"
    target = log_dir / filename
    line = json.dumps(payload, separators=(",", ":")) + "\n"
    fd = os.open(
        target,
        os.O_CREAT | os.O_APPEND | os.O_WRONLY | getattr(os, "O_NOFOLLOW", 0),
        0o640,
    )
    try:
        os.write(fd, line.encode("utf-8"))
    finally:
        os.close(fd)
    prune_logs(log_dir, retention_days, max_bytes)
    return filename


def prune_logs(log_dir: Path, retention_days: int, max_bytes: int) -> None:
    today = datetime.datetime.now(datetime.UTC).date()
    entries: list[tuple[datetime.date, Path, int]] = []
    try:
        for child in log_dir.iterdir():
            name = child.name
            if not (name.startswith("proxy-ingress-") and name.endswith(".ndjson")):
                continue
            stem = name[len("proxy-ingress-") : -len(".ndjson")]
            try:
                day = datetime.date.fromisoformat(stem)
                size = child.stat().st_size
            except (ValueError, OSError):
                continue
            if (today - day).days >= retention_days:
                try:
                    child.unlink()
                except OSError:
                    pass
            else:
                entries.append((day, child, size))
    except OSError:
        return
    entries.sort(key=lambda item: (item[0], item[1].name))
    total = sum(size for _, _, size in entries)
    idx = 0
    while total > max_bytes and idx + 1 < len(entries):
        _, path, size = entries[idx]
        try:
            path.unlink()
            total -= size
        except OSError:
            pass
        idx += 1


async def read_http_head(reader: asyncio.StreamReader) -> bytes:
    buf = bytearray()
    while b"\r\n\r\n" not in buf:
        chunk = await reader.read(8192)
        if not chunk:
            break
        buf.extend(chunk)
        if len(buf) > 1024 * 1024:
            break
    return bytes(buf)


def parse_request_head(head_bytes: bytes) -> tuple[str, str, dict[str, str]]:
    text = head_bytes.decode("latin-1", errors="replace")
    lines = text.split("\r\n")
    parts = lines[0].split(" ") if lines else []
    method = parts[0] if len(parts) >= 1 else "GET"
    path = parts[1] if len(parts) >= 2 else "/"
    headers: dict[str, str] = {}
    for line in lines[1:]:
        if ":" not in line:
            continue
        key, value = line.split(":", 1)
        headers[key.strip().lower()] = value.strip()
    return method, path, headers


def parse_status_code(head_bytes: bytes) -> int | None:
    first_line = head_bytes.split(b"\r\n", 1)[0].decode("latin-1", errors="replace")
    parts = first_line.split(" ")
    if len(parts) >= 2:
        try:
            return int(parts[1])
        except ValueError:
            return None
    return None


DRM_VRAM_RE = re.compile(r"^drm-memory-vram:\s+(\d+)\s+([KMG]?i?B)$", re.IGNORECASE)
DRM_CLIENT_RE = re.compile(r"^drm-client-id:\s+(\S+)$")
DRM_PDEV_RE = re.compile(r"^drm-pdev:\s+(\S+)$")
SIZE_UNITS = {
    "b": 1,
    "kib": 1024,
    "kb": 1024,
    "mib": 1024 * 1024,
    "mb": 1024 * 1024,
    "gib": 1024 * 1024 * 1024,
    "gb": 1024 * 1024 * 1024,
}


def find_drm_device_dir(pci_address: str, drm_root: Path = Path("/sys/class/drm")) -> Path | None:
    target = pci_address.strip().lower()
    try:
        entries = sorted(drm_root.iterdir())
    except OSError:
        return None
    for entry in entries:
        if not entry.name.startswith("card") or "-" in entry.name:
            continue
        dev_dir = entry / "device"
        uevent = dev_dir / "uevent"
        try:
            text = uevent.read_text(encoding="utf-8", errors="replace")
        except OSError:
            continue
        for line in text.splitlines():
            if line.startswith("PCI_SLOT_NAME="):
                slot = line.split("=", 1)[1].strip().lower()
                if slot == target:
                    return dev_dir
    return None


def read_drm_vram_bytes(dev_dir: Path) -> tuple[int, int] | None:
    try:
        total = int((dev_dir / "mem_info_vram_total").read_text(encoding="utf-8").strip())
        used = int((dev_dir / "mem_info_vram_used").read_text(encoding="utf-8").strip())
        return total, used
    except (OSError, ValueError):
        return None


def read_evictable_vram_bytes(
    pci_address: str,
    process_names: list[str],
    proc_root: Path = Path("/proc"),
) -> int:
    if not process_names:
        return 0
    allowed = {name.strip() for name in process_names if name.strip()}
    if not allowed:
        return 0
    target_pci = pci_address.strip().lower()
    seen_clients: dict[tuple[int, str], int] = {}
    try:
        entries = list(proc_root.iterdir())
    except OSError:
        return 0
    for entry in entries:
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        try:
            comm = (entry / "comm").read_text(encoding="utf-8", errors="replace").strip()
        except OSError:
            continue
        if comm not in allowed:
            continue
        fdinfo_dir = entry / "fdinfo"
        try:
            fds = list(fdinfo_dir.iterdir())
        except OSError:
            continue
        for fd_file in fds:
            try:
                content = fd_file.read_text(encoding="utf-8", errors="replace")
            except OSError:
                continue
            pdev = None
            client_id = None
            vram = None
            for line in content.splitlines():
                m_p = DRM_PDEV_RE.match(line)
                if m_p:
                    pdev = m_p.group(1).strip().lower()
                    continue
                m_c = DRM_CLIENT_RE.match(line)
                if m_c:
                    client_id = m_c.group(1).strip()
                    continue
                m_v = DRM_VRAM_RE.match(line)
                if m_v:
                    unit = m_v.group(2).lower()
                    vram = int(m_v.group(1)) * SIZE_UNITS.get(unit, 1)
            if pdev == target_pci and client_id is not None and vram is not None:
                key = (pid, client_id)
                if vram > seen_clients.get(key, 0):
                    seen_clients[key] = vram
    return sum(seen_clients.values())


def query_running_models(upstream_host: str, upstream_port: int, timeout_s: float = 0.35) -> set[str]:
    conn: http.client.HTTPConnection | None = None
    try:
        conn = http.client.HTTPConnection(upstream_host, upstream_port, timeout=timeout_s)
        conn.request("GET", "/running")
        resp = conn.getresponse()
        body = resp.read()
        if resp.status != 200:
            return set()
        payload = json.loads(body.decode("utf-8", errors="replace"))
        running = payload.get("running", [])
        result: set[str] = set()
        if isinstance(running, list):
            for item in running:
                if isinstance(item, str):
                    result.add(item)
                elif isinstance(item, dict):
                    model_id = item.get("model")
                    state = str(item.get("state", "ready")).lower()
                    if isinstance(model_id, str) and state in ("ready", "starting"):
                        result.add(model_id)
        return result
    except (OSError, ValueError, http.client.HTTPException):
        return set()
    finally:
        if conn is not None:
            with contextlib.suppress(OSError):
                conn.close()


def probe_gpu_lock_available(lock_path: str) -> bool:
    if not os.path.exists(lock_path):
        return True
    fd = -1
    try:
        fd = os.open(lock_path, os.O_RDONLY)
        try:
            fcntl.flock(fd, fcntl.LOCK_SH | fcntl.LOCK_NB)
            fcntl.flock(fd, fcntl.LOCK_UN)
            return True
        except BlockingIOError:
            return False
    except OSError:
        return True
    finally:
        if fd >= 0:
            with contextlib.suppress(OSError):
                os.close(fd)


class ModelGateTable:
    def __init__(self, config_path: Path | None, routes: str | None = None) -> None:
        self.by_model: dict[str, dict] = {}
        self.vllm: tuple[str, int] | None = None
        raw = json.loads(routes) if routes else {}
        if config_path is not None:
            raw.update(json.loads(config_path.read_text(encoding="utf-8")))
        if raw.get("vllmUpstream"):
            url = urlsplit(raw["vllmUpstream"])
            if url.scheme != "http" or not url.hostname or url.path not in ("", "/") or url.query or url.fragment:
                raise ValueError("vllmUpstream must be an HTTP origin")
            self.vllm = (url.hostname, url.port or 80)
            self.hold_paths = raw.get("holdPaths", ["/run/infernix-node/holds/gamemode"])
        models = raw.get("models", {})
        if not isinstance(models, dict):
            if self.vllm:
                raise ValueError("models must be an object")
            return
        for name, spec in models.items():
            if not isinstance(spec, dict):
                continue
            canonical = spec.get("canonical_model") or name
            entry = dict(spec)
            entry["canonical_model"] = canonical
            self.by_model[name] = entry
            self.by_model[canonical] = entry
            for alias in spec.get("aliases", []) or []:
                if isinstance(alias, str) and alias:
                    self.by_model[alias] = entry
        if self.vllm:
            profiles = raw["vllmModels"]
            # Route identity is independent of optional per-model admission policy.
            for catalog in (raw.get("llamaModels", {}), profiles):
                if not isinstance(catalog, dict):
                    continue
                for name, aliases in catalog.items():
                    gate = self.by_model.setdefault(name, {"canonical_model": name})
                    for alias in aliases:
                        self.by_model[alias] = gate
            self.vllm_models = {self.canonical(name) for name in profiles}
            # One physical GPU, including requests without a per-model VRAM gate.
            paths = {spec.get("gpu_lock_path") for spec in self.by_model.values()}
            paths.add(raw.get("gpuLockPath"))
            paths.discard(None)
            if len(paths) != 1:
                raise ValueError("dual backends require one shared gpuLockPath")
            self.gpu_lock_path = paths.pop()

    def canonical(self, model: str) -> str:
        return self.by_model.get(model, {}).get("canonical_model", model)

    @property
    def enabled(self) -> bool:
        return bool(self.by_model)

    def check(self, model_name: str, upstream_host: str, upstream_port: int) -> str | None:
        gate = self.by_model.get(model_name)
        if gate is None:
            return None

        # 1. Active hold markers (e.g. gamemode) always deny, even if the model
        #    is still unloading.
        for hold_path in gate.get("hold_paths", []) or []:
            if isinstance(hold_path, str) and hold_path and os.path.exists(hold_path):
                return f"hold active ({os.path.basename(hold_path)})"

        # 2. If this model is already resident in llama-swap, admit immediately.
        canonical = gate["canonical_model"]
        running = query_running_models(upstream_host, upstream_port)
        if canonical in running or model_name in running:
            return None

        # 3. Non-blocking probe on the shared GPU gate lock (fails fast when an
        #    exclusive tenant like ComfyUI or infernix-workerd owns the GPU).
        gpu_lock_path = gate.get("gpu_lock_path")
        if isinstance(gpu_lock_path, str) and gpu_lock_path:
            if not probe_gpu_lock_available(gpu_lock_path):
                return f"gpu lock held exclusively ({os.path.basename(gpu_lock_path)})"
        return self.check_vram(gate)

    def check_vram(self, gate: dict, *, vllm: bool = False) -> str | None:
        # Only llama-swap can evict sibling llama-server processes.
        min_free_mib = gate.get("min_free_vram_mib")
        pci_addr = gate.get("drm_pci_address")
        drm_sysfs_dir = gate.get("drm_sysfs_dir")
        if not isinstance(min_free_mib, int) or min_free_mib <= 0:
            return None
        dev_dir = (
            Path(drm_sysfs_dir)
            if isinstance(drm_sysfs_dir, str) and drm_sysfs_dir
            else (find_drm_device_dir(pci_addr) if isinstance(pci_addr, str) and pci_addr else None)
        )
        vram = read_drm_vram_bytes(dev_dir) if dev_dir is not None else None
        if vram is None or (self.vllm and min(vram) < 0):
            return "cannot verify free VRAM" if self.vllm else None
        total_bytes, used_bytes = vram
        evictable = 0
        if not vllm and isinstance(pci_addr, str) and pci_addr and not drm_sysfs_dir:
            evictable = read_evictable_vram_bytes(pci_addr, gate.get("evictable_process_names", []) or [])
        non_evictable_used = max(0, used_bytes - evictable)
        effective_free_mib = max(0, total_bytes - non_evictable_used) // (1024 * 1024)
        if effective_free_mib < min_free_mib:
            return (
                f"insufficient VRAM ({effective_free_mib} MiB effective free "
                f"< {min_free_mib} MiB required)"
            )
        return None


def extract_model_from_json_body(body: bytes) -> str | None:
    if not body:
        return None
    try:
        payload = json.loads(body.decode("utf-8", errors="replace"))
    except ValueError:
        return None
    if isinstance(payload, dict):
        model = payload.get("model")
        if isinstance(model, str) and model.strip():
            return model.strip()
    return None


def build_gate_denied_response(reason: str, *, dual: bool = False) -> bytes:
    payload = json.dumps(
        {
            "error": {
                "message": f"GPU unavailable: {reason}",
                "type": "gpu_unavailable" if dual else "server_error",
                "code": "gpu_unavailable",
            }
        },
        separators=(",", ":"),
    ).encode("utf-8")
    head = (
        "HTTP/1.1 503 Service Unavailable\r\n"
        "Content-Type: application/json\r\n"
        f"Content-Length: {len(payload)}\r\n"
        "X-Should-Retry: false\r\n"
        "Connection: close\r\n"
        "\r\n"
    ).encode("latin-1")
    return head + payload


async def read_full_request_body(
    client_reader: asyncio.StreamReader,
    initial_body: bytes,
    headers: dict[str, str],
) -> tuple[bytes, bytes]:
    """Read the full HTTP request body for gate inspection.

    Returns (decoded_body_for_json_parse, raw_wire_body_to_forward).
    """
    chunked = "chunked" in headers.get("transfer-encoding", "").lower()
    if chunked:
        buf = bytearray(initial_body)
        decoded = bytearray()
        raw = bytearray()
        pos = 0

        async def ensure(n: int) -> bool:
            while len(buf) - pos < n:
                chunk = await client_reader.read(65536)
                if not chunk:
                    return False
                buf.extend(chunk)
            return True

        while True:
            while True:
                idx = buf.find(b"\r\n", pos)
                if idx != -1:
                    break
                chunk = await client_reader.read(65536)
                if not chunk:
                    return bytes(decoded), bytes(buf)
                buf.extend(chunk)
            size_line = bytes(buf[pos : idx + 2])
            raw.extend(size_line)
            pos = idx + 2
            try:
                size = int(size_line.split(b";", 1)[0].strip(), 16)
            except ValueError:
                break
            if size == 0:
                if await ensure(2):
                    raw.extend(buf[pos : pos + 2])
                break
            if not await ensure(size + 2):
                break
            decoded.extend(buf[pos : pos + size])
            raw.extend(buf[pos : pos + size + 2])
            pos += size + 2
        return bytes(decoded), bytes(raw)

    content_length = int(headers.get("content-length", "0") or "0")
    buf = bytearray(initial_body)
    remaining = max(0, content_length - len(buf))
    while remaining > 0:
        chunk = await client_reader.read(min(65536, remaining))
        if not chunk:
            break
        buf.extend(chunk)
        remaining -= len(chunk)
    raw_bytes = bytes(buf)
    return raw_bytes, raw_bytes


class AdmissionDenied(Exception):
    pass


class BodyTooLarge(ValueError):
    pass


async def read_entity(reader: asyncio.StreamReader, headers: dict[str, str], limit: int = BODY_LIMIT) -> bytes | bytearray:
    """Dual mode buffers one decoded entity, not a second copy of the chunk framing."""
    if "transfer-encoding" not in headers:
        size = int(headers.get("content-length", "0"))
        if size > limit:
            raise BodyTooLarge
        return await reader.readexactly(size)
    if headers["transfer-encoding"].lower() != "chunked" or "content-length" in headers:
        raise ValueError("ambiguous request framing")
    body = bytearray()
    while True:
        size = int((await reader.readuntil(b"\r\n")).split(b";", 1)[0], 16)
        if not size:
            while await reader.readuntil(b"\r\n") != b"\r\n":
                pass
            return body
        if len(body) + size > limit:
            raise BodyTooLarge
        body.extend(await reader.readexactly(size))
        if await reader.readexactly(2) != b"\r\n":
            raise ValueError("invalid chunk terminator")


def json_response(payload: dict, headers: bytes = b"") -> bytes:
    body = json.dumps(payload, separators=(",", ":")).encode()
    return (
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n"
        + headers
        + f"Content-Length: {len(body)}\r\n\r\n".encode() + body
    )


async def control_request(address: tuple[str, int], method: str, path: str) -> dict:
    """Internal probes/unloads only. The caller owns the whole operation's deadline."""
    reader, writer = await asyncio.open_connection(*address)
    try:
        writer.write(
            f"{method} {path} HTTP/1.1\r\nHost: {address[0]}:{address[1]}\r\n"
            "Content-Length: 0\r\nConnection: close\r\n\r\n".encode()
        )
        await writer.drain()
        head = await reader.readuntil(b"\r\n\r\n")
        if parse_status_code(head) != 200:
            raise ValueError("backend control request failed")
        _, _, headers = parse_request_head(head)
        if "content-length" in headers or "transfer-encoding" in headers:
            body = await read_entity(reader, headers)
        else:
            body = await reader.read()
        if path in ("/unload", "/internal/unload"):
            return {}  # Both unloads are followed by an independent residency check.
        payload = json.loads(body)
        if not isinstance(payload, dict):
            raise ValueError("invalid backend response")
        return payload
    finally:
        writer.close()


CONTROL_ERRORS = (OSError, ValueError, asyncio.IncompleteReadError, asyncio.LimitOverrunError)


async def watch_disconnect(client: asyncio.StreamReader, upstream: asyncio.StreamWriter) -> None:
    # The entire request has been consumed. EOF must wake even a silent SSE
    # read, so the supervisor can see the disconnect and retire its lease.
    with contextlib.suppress(OSError):
        if await client.read(1):
            return
    upstream.transport.abort()


class LocalArbiter:
    def __init__(self, llama: tuple[str, int], gates: ModelGateTable) -> None:
        if llama == gates.vllm:
            raise ValueError("llama-swap and vllmUpstream must be distinct")
        self.llama = llama
        self.vllm = gates.vllm
        self.gates = gates
        self.mutex = asyncio.Lock()
        self.reserved_model: str | None = None
        self.reservations = 0
        # A lost request or interrupted unload is not proof of worker exit.
        self.needs_drain: set[tuple[str, int]] = set()

    async def models(self) -> dict:
        async def fetch(address):
            try:
                async with asyncio.timeout(1):
                    data = (await control_request(address, "GET", "/v1/models")).get("data")
                    if isinstance(data, list):
                        return data
            except CONTROL_ERRORS:
                pass
            return None

        lists = await asyncio.gather(fetch(self.llama), fetch(self.vllm))
        if all(items is None for items in lists):
            raise OSError("no model catalog available")
        merged = {}
        for items in lists:
            for item in items or []:
                if isinstance(item, dict) and isinstance(item.get("id"), str):
                    merged.setdefault(item["id"], item)
        return {"object": "list", "data": list(merged.values())}

    async def resident(self, address: tuple[str, int]) -> dict[str, str]:
        # Unlike the legacy best-effort /running probe, unknown is never idle.
        if address == self.vllm:
            health = await control_request(address, "GET", "/health")
            state, model = health.get("state"), health.get("active_model")
            if health.get("status") != "ok" or "active_model" not in health:
                raise ValueError("invalid supervisor health")
            if state == "idle" and model is None:
                return {}
            if state in ("starting", "ready", "unloading") and isinstance(model, str) and model:
                return {self.gates.canonical(model): state}
            raise ValueError("unknown supervisor state")
        running = (await control_request(address, "GET", "/running")).get("running")
        if not isinstance(running, list):
            raise ValueError("invalid llama-swap status")
        result = {}
        for item in running:
            model = item.get("model") if isinstance(item, dict) else item
            if not isinstance(model, str) or not model:
                raise ValueError("unknown llama-swap model")
            state = item.get("state", "ready") if isinstance(item, dict) else "ready"
            result[self.gates.canonical(model)] = str(state).lower()
        return result

    async def drain(self, address: tuple[str, int]) -> None:
        self.needs_drain.add(address)
        if address == self.vllm:
            await control_request(address, "POST", "/internal/unload")
        else:
            await control_request(address, "GET", "/unload")
        while await self.resident(address):
            await asyncio.sleep(0.05)
        self.needs_drain.discard(address)

    async def unload(self, *, held_model: str | None = None) -> None:
        try:
            async with asyncio.timeout(URGENT_TIMEOUT), self.mutex:
                # Don't evict a new resident if GameMode ended during the wait.
                if held_model is not None and not self.hold_reason(held_model):
                    return
                if self.reservations:
                    raise AdmissionDenied("inference in progress")
                results = await asyncio.gather(
                    self.drain(self.llama), self.drain(self.vllm), return_exceptions=True
                )
                if any(isinstance(result, BaseException) for result in results):
                    raise AdmissionDenied("could not confirm both engines idle")
        except TimeoutError:
            raise AdmissionDenied("unload deadline expired") from None

    def release(self) -> None:
        # No await: a completed stream can retire even while a probe is pending.
        self.reservations -= 1
        if not self.reservations:
            self.reserved_model = None

    async def read_inference(self, reader, headers, endpoint) -> tuple[str, bytes | bytearray]:
        small = endpoint in ("/v1/embeddings", "/v1/rerank", "/embedding", "/rerank")
        body = await read_entity(reader, headers, 2 * 1024 * 1024 if small else BODY_LIMIT)
        if endpoint.startswith("/upstream/"):
            # llama-swap takes the model from the path, even for GET /health
            # and raw llama.cpp requests with no OpenAI model field.
            name = endpoint.split("/", 3)[2]
            canonical = self.gates.canonical(name)
            if not name or canonical in self.gates.vllm_models:
                raise ValueError("invalid llama-swap upstream model")
            return canonical, body
        payload = json.loads(body)
        model = payload.get("model") if isinstance(payload, dict) else None
        if not isinstance(model, str) or not model.strip():
            raise ValueError("missing model")
        canonical = self.gates.canonical(model.strip())
        if (
            canonical in self.gates.vllm_models
            and endpoint == "/v1/chat/completions"
            and "grammar" in payload
            and "structured_outputs" not in payload
        ):
            payload["structured_outputs"] = {"grammar": payload.pop("grammar")}
            del body
            body = json.dumps(payload, separators=(",", ":"), ensure_ascii=False).encode()
        return canonical, body

    def hold_reason(self, model: str) -> str | None:
        gate = self.gates.by_model.get(model, {})
        for path in (*self.gates.hold_paths, *gate.get("hold_paths", [])):
            try:
                os.stat(path)
            except FileNotFoundError:
                continue
            except OSError:
                return "cannot verify holds"
            return f"hold active ({os.path.basename(path)})"
        return None

    def check_holds(self, model: str) -> None:
        if reason := self.hold_reason(model):
            raise AdmissionDenied(reason)

    async def reserve(self, canonical: str, lease: contextlib.ExitStack) -> tuple[tuple[str, int], bool]:
        gate = self.gates.by_model.get(canonical, {})
        vllm = canonical in self.gates.vllm_models
        target, peer = (self.vllm, self.llama) if vllm else (self.llama, self.vllm)

        try:
            async with asyncio.timeout(SWITCH_TIMEOUT), self.mutex:
                self.check_holds(canonical)
                try:
                    lock = lease.enter_context(open(self.gates.gpu_lock_path, "rb"))
                    fcntl.flock(lock, fcntl.LOCK_SH | fcntl.LOCK_NB)
                except OSError:
                    raise AdmissionDenied("gpu lock unavailable") from None

                if self.reservations and self.reserved_model != canonical:
                    raise AdmissionDenied("another model is reserved")
                if peer in self.needs_drain or await self.resident(peer):
                    if self.reservations:
                        raise AdmissionDenied("conflicting engine residency")
                    await self.drain(peer)
                active = await self.resident(target)
                hit = active.get(canonical) == "ready"
                if self.reservations and (not hit or target in self.needs_drain):
                    raise AdmissionDenied("model startup or cleanup in progress")
                if target in self.needs_drain or (vllm and active and not hit):
                    await self.drain(target)
                    hit = False
                if not hit and gate.get("min_free_vram_mib"):
                    reason = await asyncio.to_thread(self.gates.check_vram, gate, vllm=vllm)
                    if reason:
                        raise AdmissionDenied(reason)
                self.check_holds(canonical)
                # The reservation fences cold startup and the entire response, not
                # just dispatch. Only confirmed hits on this same model may join.
                self.reserved_model = canonical
                self.reservations += 1
                lease.callback(self.release)
                return target, hit
        except CONTROL_ERRORS:
            raise AdmissionDenied("could not verify GPU admission or peer exit") from None


class ObserveProxy:
    def __init__(
        self,
        listen_host: str,
        listen_port: int,
        upstream_host: str,
        upstream_port: int,
        log_dir: Path,
        status_path: Path,
        cold_load_threshold_ms: int,
        retention_days: int,
        max_bytes: int,
        gates: ModelGateTable | None = None,
    ) -> None:
        self.listen_host = listen_host
        self.listen_port = listen_port
        self.upstream_host = upstream_host
        self.upstream_port = upstream_port
        self.log_dir = log_dir
        self.status_path = status_path
        self.cold_load_threshold_ms = cold_load_threshold_ms
        self.retention_days = retention_days
        self.max_bytes = max_bytes
        self.gates = gates or ModelGateTable(None)
        self.arbiter = LocalArbiter((upstream_host, upstream_port), self.gates) if self.gates.vllm else None
        self.boot_id = read_boot_id()
        self.in_flight = 0
        self.total_observed = 0
        self.latest_file = ""

    def write_heartbeat(self) -> None:
        atomic_write_json(
            self.status_path,
            {
                "schema_version": 1,
                "boot_id": self.boot_id,
                "boottime_ns": boottime_ns(),
                "wall_clock_ms": wall_ms(),
                "in_flight": self.in_flight,
                "total_observed": self.total_observed,
                "latest_file": self.latest_file,
            },
        )

    async def heartbeat_loop(self, stop_event: asyncio.Event) -> None:
        while not stop_event.is_set():
            try:
                self.write_heartbeat()
            except OSError:
                pass
            try:
                await asyncio.wait_for(stop_event.wait(), timeout=1.0)
            except TimeoutError:
                pass

    async def handle_client(
        self, client_reader: asyncio.StreamReader, client_writer: asyncio.StreamWriter
    ) -> None:
        try:
            raw_head = (
                await client_reader.readuntil(b"\r\n\r\n")
                if self.arbiter else await read_http_head(client_reader)
            )
        except (asyncio.IncompleteReadError, asyncio.LimitOverrunError):
            client_writer.close()
            return
        if not raw_head:
            client_writer.close()
            return

        sep_idx = raw_head.find(b"\r\n\r\n")
        if sep_idx == -1:
            head_part = raw_head
            initial_body = b""
        else:
            head_part = raw_head[: sep_idx + 4]
            initial_body = raw_head[sep_idx + 4 :]

        method, path, headers = parse_request_head(head_part)
        endpoint = unquote(path.split("?", 1)[0])
        upstream = endpoint.startswith("/upstream/")
        observe = upstream or (method.upper() == "POST" and is_inference_path(endpoint))
        dual_request = self.arbiter is not None and observe

        request_id = uuid.uuid4().hex
        route = classify_route(headers, self.listen_port)
        ingress_ns = boottime_ns()
        ingress_wall = wall_ms()

        # Force upstream Connection: close so one TCP stream == one request lifecycle.
        req_lines = head_part.decode("latin-1", errors="replace").split("\r\n")
        filtered = [req_lines[0]]
        for line in req_lines[1:]:
            if not line:
                continue
            if line.lower().startswith("connection:"):
                continue
            if dual_request and line.partition(":")[0].lower() in (
                "content-length", "transfer-encoding", "trailer", "expect", "x-infernix-require-resident"
            ):
                continue
            filtered.append(line)
        filtered.append("Connection: close")

        if observe:
            self.in_flight += 1

        upstream_writer: asyncio.StreamWriter | None = None
        status_code: int | None = None
        first_headers_ns: int | None = None
        first_token_ns: int | None = None
        last_token_ns: int | None = None
        token_chunks = 0
        max_inter_token_gap_ms = 0
        is_sse = False
        gate_denied_reason: str | None = None
        buffered_wire_body: bytes | bytearray | None = None
        target = (self.upstream_host, self.upstream_port)
        lease = contextlib.ExitStack() if dual_request else None
        pending = False
        reserved = False

        try:
            if self.arbiter and method == "GET" and endpoint == "/v1/models":
                client_writer.write(json_response(await self.arbiter.models()))
                await client_writer.drain()
                return
            if self.arbiter and method in ("GET", "POST") and endpoint == "/unload":
                await self.arbiter.unload()
                client_writer.write(json_response({"unloaded": True}, b"X-Infernix-Unloaded: both\r\n"))
                await client_writer.drain()
                return
            if dual_request:
                if headers.get("expect", "").lower() == "100-continue":
                    client_writer.write(b"HTTP/1.1 100 Continue\r\n\r\n")
                    await client_writer.drain()
                try:
                    model, buffered_wire_body = await self.arbiter.read_inference(client_reader, headers, endpoint)
                except (ValueError, RecursionError, asyncio.LimitOverrunError) as error:
                    status_code = 413 if isinstance(error, BodyTooLarge) else 400
                    message = "413 Payload Too Large" if status_code == 413 else "400 Bad Request"
                    client_writer.write(
                        f"HTTP/1.1 {message}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".encode()
                    )
                    await client_writer.drain()
                    return
                target, hit = await self.arbiter.reserve(model, lease)
                reserved = True
                if target == self.arbiter.vllm and hit:
                    # A health snapshot isn't a lease. Don't let a TTL race
                    # turn a warm admission into an unchecked cold launch.
                    filtered.append("X-Infernix-Require-Resident: true")
                if target == self.arbiter.vllm and not endpoint.startswith("/v1/"):
                    mapped = {
                        "/completion": "/v1/completions",
                        "/embedding": "/v1/embeddings",
                        "/rerank": "/v1/rerank",
                    }[endpoint]
                    filtered[0] = filtered[0].replace(endpoint, mapped, 1)
                filtered.append(f"Content-Length: {len(buffered_wire_body)}")
            elif observe and self.gates.enabled:
                if upstream:
                    requested_model = endpoint.split("/", 3)[2]
                else:
                    decoded_body, buffered_wire_body = await read_full_request_body(
                        client_reader, initial_body, headers
                    )
                    requested_model = extract_model_from_json_body(decoded_body)
                if requested_model:
                    gate_denied_reason = self.gates.check(
                        requested_model, self.upstream_host, self.upstream_port
                    )
                    if gate_denied_reason is not None:
                        raise AdmissionDenied(gate_denied_reason)

            forwarded_head = ("\r\n".join(filtered) + "\r\n\r\n").encode("latin-1")
            if dual_request:
                deadline = asyncio.get_running_loop().time() + STARTUP_TIMEOUT
                async with asyncio.timeout_at(deadline):
                    upstream_reader, upstream_writer = await asyncio.open_connection(*target)
                self.arbiter.check_holds(model)
                pending = True
                disconnect = asyncio.create_task(watch_disconnect(client_reader, upstream_writer))
                lease.callback(disconnect.cancel)
            else:
                upstream_reader, upstream_writer = await asyncio.open_connection(*target)
            upstream_writer.write(forwarded_head)
            if buffered_wire_body is not None:
                if buffered_wire_body:
                    upstream_writer.write(buffered_wire_body)
                if dual_request:
                    async with asyncio.timeout_at(deadline):
                        await upstream_writer.drain()
                else:
                    await upstream_writer.drain()
                del buffered_wire_body
                body_task: asyncio.Task[None] | None = None
            else:
                if initial_body:
                    upstream_writer.write(initial_body)
                await upstream_writer.drain()

                content_length = int(headers.get("content-length", "0") or "0")
                remaining_req = max(0, content_length - len(initial_body))
                chunked_req = "chunked" in headers.get("transfer-encoding", "").lower()

                async def forward_request_body() -> None:
                    nonlocal remaining_req
                    assert upstream_writer is not None
                    if chunked_req:
                        while True:
                            line = await client_reader.readline()
                            if not line:
                                break
                            upstream_writer.write(line)
                            try:
                                size = int(line.split(b";", 1)[0].strip(), 16)
                            except ValueError:
                                break
                            if size == 0:
                                tail = await client_reader.readuntil(b"\r\n")
                                upstream_writer.write(tail)
                                await upstream_writer.drain()
                                break
                            data = await client_reader.readexactly(size + 2)
                            upstream_writer.write(data)
                            await upstream_writer.drain()
                    else:
                        while remaining_req > 0:
                            chunk = await client_reader.read(min(65536, remaining_req))
                            if not chunk:
                                break
                            upstream_writer.write(chunk)
                            remaining_req -= len(chunk)
                        await upstream_writer.drain()

                body_task = asyncio.create_task(forward_request_body())

            # Forward response headers and body while observing streaming SSE timestamps.
            resp_head_buf = bytearray()
            headers_parsed = False
            sse_line_buf = bytearray()

            while True:
                if dual_request and not headers_parsed:
                    async with asyncio.timeout_at(deadline):
                        chunk = await upstream_reader.readuntil(b"\r\n\r\n")
                else:
                    chunk = await upstream_reader.read(16384)
                if not chunk:
                    pending = dual_request and disconnect.done()
                    break
                now_ns = boottime_ns()
                if not headers_parsed:
                    resp_head_buf.extend(chunk)
                    idx = resp_head_buf.find(b"\r\n\r\n")
                    if idx != -1:
                        headers_parsed = True
                        first_headers_ns = now_ns
                        resp_head = bytes(resp_head_buf[: idx + 4])
                        status_code = parse_status_code(resp_head)
                        is_sse = b"text/event-stream" in resp_head.lower()
                        tail = bytes(resp_head_buf[idx + 4 :])
                        if observe and is_sse and tail:
                            sse_line_buf.extend(tail)
                elif observe and is_sse:
                    sse_line_buf.extend(chunk)

                if observe and is_sse and sse_line_buf:
                    while b"\n" in sse_line_buf:
                        nl = sse_line_buf.find(b"\n")
                        line = bytes(sse_line_buf[:nl]).strip()
                        del sse_line_buf[: nl + 1]
                        if line.startswith(b"data:") and line != b"data: [DONE]":
                            if first_token_ns is None:
                                first_token_ns = now_ns
                            elif last_token_ns is not None:
                                gap_ms = max(0, (now_ns - last_token_ns) // 1_000_000)
                                max_inter_token_gap_ms = max(max_inter_token_gap_ms, gap_ms)
                            last_token_ns = now_ns
                            token_chunks += 1

                client_writer.write(chunk)
                await client_writer.drain()

            if body_task is not None:
                body_task.cancel()
                with contextlib.suppress(asyncio.CancelledError, OSError, asyncio.IncompleteReadError):
                    await body_task
        except AdmissionDenied as error:
            first_headers_ns = boottime_ns()
            status_code = 503
            gate_denied_reason = str(error)
            with contextlib.suppress(OSError):
                client_writer.write(build_gate_denied_response(gate_denied_reason, dual=self.arbiter is not None))
                await client_writer.drain()
        except CONTROL_ERRORS:
            if status_code is None:
                with contextlib.suppress(OSError):
                    client_writer.write(
                        b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    await client_writer.drain()
                status_code = 502
        finally:
            if upstream_writer is not None:
                with contextlib.suppress(OSError):
                    if pending:
                        upstream_writer.transport.abort()
                    else:
                        upstream_writer.close()
            # Cancelling an established llama.cpp response stops generation,
            # not residency. A peer switch still probes and drains llama-swap.
            if pending and (target == self.arbiter.vllm or status_code != 200):
                self.arbiter.needs_drain.add(target)
            if lease is not None:
                lease.close()
                if reserved and not self.arbiter.reservations and self.arbiter.hold_reason(model):
                    try:
                        await self.arbiter.unload(held_model=model)
                    except AdmissionDenied as error:
                        print(f"deferred hold eviction failed: {error}", file=sys.stderr)
            with contextlib.suppress(OSError):
                client_writer.close()
            if observe:
                self.in_flight = max(0, self.in_flight - 1)
                term_ns = boottime_ns()
                term_wall = max(ingress_wall + 1, wall_ms())
                headers_wait_ms = (
                    max(0, (first_headers_ns - ingress_ns) // 1_000_000)
                    if first_headers_ns is not None
                    else max(0, (term_ns - ingress_ns) // 1_000_000)
                )
                queued_cold_load = headers_wait_ms >= self.cold_load_threshold_ms
                ttft_ms = (
                    max(0, (first_token_ns - ingress_ns) // 1_000_000)
                    if first_token_ns is not None
                    else None
                )
                record = {
                    "schema_version": 1,
                    "request_id": request_id,
                    "route": route,
                    "path": path.split("?", 1)[0],
                    "boot_id": self.boot_id,
                    "ingress_boottime_ns": ingress_ns,
                    "terminated_boottime_ns": term_ns,
                    "ingress_ms": ingress_wall,
                    "terminated_ms": term_wall,
                    "queued_cold_load": queued_cold_load,
                    "headers_wait_ms": headers_wait_ms,
                    "first_token_boottime_ns": first_token_ns,
                    "ttft_ms": ttft_ms,
                    "token_chunks": token_chunks,
                    "max_inter_token_gap_ms": max_inter_token_gap_ms if token_chunks > 1 else None,
                    "status_code": status_code,
                    "gate_denied": gate_denied_reason is not None,
                    "gate_reason": gate_denied_reason,
                }
                try:
                    self.latest_file = append_ndjson(
                        self.log_dir, record, self.retention_days, self.max_bytes
                    )
                    self.total_observed += 1
                    self.write_heartbeat()
                except OSError:
                    pass


async def run_proxy(args: argparse.Namespace) -> None:
    gates = ModelGateTable(
        Path(args.gates_config) if args.gates_config else None,
        os.environ.get("INFERNIX_VLLM_ROUTES"),
    )
    proxy = ObserveProxy(
        listen_host=args.listen_host,
        listen_port=args.listen_port,
        upstream_host=args.upstream_host,
        upstream_port=args.upstream_port,
        log_dir=Path(args.log_dir),
        status_path=Path(args.status_path),
        cold_load_threshold_ms=args.cold_load_threshold_ms,
        retention_days=args.retention_days,
        max_bytes=args.max_bytes,
        gates=gates,
    )
    stop_event = asyncio.Event()
    loop = asyncio.get_running_loop()
    for sig in (signal.SIGINT, signal.SIGTERM):
        loop.add_signal_handler(sig, stop_event.set)

    server = await asyncio.start_server(
        proxy.handle_client, args.listen_host, args.listen_port
    )
    heartbeat_task = asyncio.create_task(proxy.heartbeat_loop(stop_event))
    try:
        async with server:
            await stop_event.wait()
    finally:
        stop_event.set()
        await heartbeat_task


def main() -> int:
    parser = argparse.ArgumentParser(description="Infernix llama-swap Stage 1a observe proxy")
    parser.add_argument("--listen-host", required=True)
    parser.add_argument("--listen-port", type=int, required=True)
    parser.add_argument("--upstream-host", default="127.0.0.1")
    parser.add_argument("--upstream-port", type=int, required=True)
    parser.add_argument("--log-dir", required=True)
    parser.add_argument("--status-path", required=True)
    parser.add_argument("--cold-load-threshold-ms", type=int, default=1500)
    parser.add_argument("--retention-days", type=int, default=21)
    parser.add_argument("--max-bytes", type=int, default=134217728)
    parser.add_argument(
        "--gates-config", default=None,
        help="JSON model gates; dual mode uses vllmUpstream, vllmModels, gpuLockPath and optional llamaModels and holdPaths",
    )
    args = parser.parse_args()
    asyncio.run(run_proxy(args))
    return 0


if __name__ == "__main__":
    sys.exit(main())
