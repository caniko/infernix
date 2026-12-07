"""Passive HTTP/SSE reverse proxy for llama-swap Stage 1a observation.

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
import json
import os
import signal
import sys
import tempfile
import time
import uuid
from pathlib import Path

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
        raw_head = await read_http_head(client_reader)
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
        observe = method.upper() == "POST" and is_inference_path(path)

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
            filtered.append(line)
        filtered.append("Connection: close")
        forwarded_head = ("\r\n".join(filtered) + "\r\n\r\n").encode("latin-1")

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

        try:
            upstream_reader, upstream_writer = await asyncio.open_connection(
                self.upstream_host, self.upstream_port
            )
            upstream_writer.write(forwarded_head)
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
                chunk = await upstream_reader.read(16384)
                if not chunk:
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

            body_task.cancel()
            with contextlib.suppress(asyncio.CancelledError, OSError, asyncio.IncompleteReadError):
                await body_task
        except (OSError, asyncio.IncompleteReadError, ValueError):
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
                    upstream_writer.close()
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
    args = parser.parse_args()
    asyncio.run(run_proxy(args))
    return 0


if __name__ == "__main__":
    sys.exit(main())
