import contextlib
import hashlib
import importlib.util
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch


spec = importlib.util.spec_from_file_location("model_fetch", Path(__file__).with_name("model-fetch.py"))
fetch = importlib.util.module_from_spec(spec)
with patch.dict(sys.modules, {"huggingface_hub": Mock()}):
    spec.loader.exec_module(fetch)


SHARD = "model-00001-of-00002.safetensors"
OTHER = "model-00002-of-00002.safetensors"
INDEX = "model.safetensors.index.json"


def pins(files):
    return [{"file": name, "sizeBytes": len(data), "sha256": hashlib.sha256(data).hexdigest()}
            for name, data in files.items()]


class ModelFetchTest(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.dest = self.root / "models"
        self.staging = self.root / "stage"
        self.payload = {
            "config.json": b"{}",
            "tokenizer/merges.txt": b"a b",
            INDEX: json.dumps({"weight_map": {"a": SHARD, "b": OTHER}}).encode(),
            SHARD: b"first", OTHER: b"second",
        }
        self.job = {
            "kind": "hf-snapshot", "repo": "org/model", "modelId": "example", "rev": "a" * 40,
            "files": pins(self.payload), "stagingDir": str(self.staging), "reserveBytes": 64,
            "publish": {"type": "hf-snapshot", "destDir": str(self.dest), "manifestName": "COMPLETE.json"},
        }
        self.target = self.dest / self.job["modelId"] / self.job["rev"]
        self.marker = self.target / "COMPLETE.json"
        self.download = self.enterContext(patch.object(fetch, "snapshot_download", side_effect=self.populate))
        self.enterContext(contextlib.redirect_stdout(io.StringIO()))

    def populate(self, *, local_dir, **kwargs):
        for name, data in self.payload.items():
            path = Path(local_dir) / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)

    def provision(self, **overrides):
        path = self.root / "job.json"
        path.write_text(json.dumps(self.job | overrides))
        with patch.object(sys, "argv", ["model-fetch", str(path)]):
            fetch.main()

    def test_exact_install_and_reuse(self):
        def download(**kwargs):
            self.assertFalse(self.target.exists())
            self.populate(**kwargs)
            cache = Path(kwargs["local_dir"]) / ".cache/huggingface/download"
            cache.mkdir(parents=True)
            (cache / (SHARD + ".metadata")).touch()
            (cache.parent / "CACHEDIR.TAG").touch()
            (cache.parent / ".gitignore").touch()

        self.download.side_effect = download
        self.provision()
        call = self.download.call_args.kwargs
        self.assertEqual(call["repo_id"], self.job["repo"])
        self.assertEqual(call["revision"], self.job["rev"])
        self.assertEqual(call["allow_patterns"], list(self.payload))
        self.assertTrue(Path(call["local_dir"]).is_relative_to(self.staging))
        expected = {key: self.job[key] for key in ("repo", "rev", "modelId", "files")}
        self.assertEqual(json.loads(self.marker.read_text()), {"schemaVersion": 1, **expected})
        self.assertEqual({str(p.relative_to(self.target)): p.read_bytes() for p in self.target.rglob("*")
                          if p.is_file() and p != self.marker}, self.payload)
        self.provision()
        self.download.assert_called_once()

    def test_invalid_pins_before_download(self):
        files = self.job["files"]
        cases = [{"rev": rev} for rev in ("main", "A" * 40, "a" * 39, "a" * 41)]
        cases += [{"files": []}, {"files": files + files[:1]}, {"modelId": "../other"}, {"modelId": "/tmp"}]
        for name in ("../escape", "/absolute", "x/../y", "./config", "x//y", "*", "COMPLETE.json", "tokenizer"):
            cases.append({"files": files + [dict(files[0], file=name)]})
        for fields in ({"sha256": "A" * 64}, {"sha256": "a" * 63}, {"sizeBytes": 0}, {"sizeBytes": True}):
            cases.append({"files": [files[0] | fields, *files[1:]]})
        for key in files[0]:
            cases.append({"files": [{k: v for k, v in files[0].items() if k != key}, *files[1:]]})
        for case in cases:
            with self.subTest(case=case), self.assertRaises(SystemExit):
                self.provision(**case)
        self.download.assert_not_called()
        self.assertFalse(self.dest.exists())

    def test_reject_bad_downloads(self):
        original = self.payload.copy()
        for name, data, error in ((SHARD, b"FIRST", "sha256"), (SHARD, b"shorter", "size"),
                                  (SHARD, None, "missing"), ("extra.bin", b"extra", "unexpected"),
                                  ("COMPLETE.json", b"{}", "unexpected"), (".cache/extra", b"x", "unexpected")):
            self.payload = original.copy()
            if data is None:
                del self.payload[name]
            else:
                self.payload[name] = data
            with self.subTest(name=name, error=error), self.assertRaisesRegex(SystemExit, error):
                self.provision()
            self.assertFalse(self.target.exists())
            self.assertEqual(list(self.staging.iterdir()), [])

    def test_index_must_reference_exact_shards(self):
        for data in (b"not json", b'{}', b'{"weight_map":{"a":"../outside"}}',
                     json.dumps({"weight_map": {"a": SHARD}}).encode()):
            self.payload[INDEX] = data
            with self.subTest(data=data), self.assertRaisesRegex(SystemExit, "index"):
                self.provision(files=pins(self.payload))
            self.assertFalse(self.target.exists())

    def test_restage_invalid_marker_or_drift(self):
        self.provision()
        for field in ("repo", "rev", "modelId", "files", "schemaVersion"):
            with self.subTest(field=field):
                marker = json.loads(self.marker.read_text())
                self.marker.write_text(json.dumps(marker | {field: None}))
                self.provision()
                self.assertEqual(json.loads(self.marker.read_text()), marker)
        self.marker.write_text("{")
        self.provision()
        self.marker.unlink()
        self.provision()
        (self.target / SHARD).write_bytes(b"FIRST")
        self.provision()
        self.assertEqual((self.target / SHARD).read_bytes(), b"first")
        (self.target / OTHER).unlink()
        (self.target / "extra").touch()
        self.provision()
        self.assertTrue((self.target / OTHER).exists())
        self.assertFalse((self.target / "extra").exists())
        self.assertEqual(self.download.call_count, 10)

    def test_failed_repair_invalidates_marker_but_preserves_old_tree(self):
        self.provision()
        (self.target / OTHER).unlink()
        self.payload[SHARD] = b"FIRST"
        with self.assertRaisesRegex(SystemExit, "sha256"):
            self.provision()
        self.assertFalse(self.marker.exists())
        self.assertEqual((self.target / SHARD).read_bytes(), b"first")

    def test_marker_rename_failure_never_publishes(self):
        with patch.object(fetch.os, "replace", side_effect=OSError("interrupted")):
            with self.assertRaisesRegex(OSError, "interrupted"):
                self.provision()
        self.assertFalse(self.target.exists())
        self.assertEqual(list(self.staging.iterdir()), [])

    def test_symlinks_in_download_and_staging(self):
        outside = self.root / "outside"
        outside.write_bytes(self.payload[SHARD])

        def download(**kwargs):
            self.populate(**kwargs)
            shard = Path(kwargs["local_dir"]) / SHARD
            shard.unlink()
            shard.symlink_to(outside)

        self.download.side_effect = download
        with self.assertRaisesRegex(SystemExit, "symlink"):
            self.provision()
        (self.staging / "stale").symlink_to(outside)
        with self.assertRaisesRegex(SystemExit, "symlink"):
            self.provision()
        self.download.assert_called_once()
        self.assertFalse(self.target.exists())
        self.assertEqual(outside.read_bytes(), b"first")

    def test_unsafe_installed_shard_revokes_readiness(self):
        self.provision()
        shard = self.target / SHARD
        shard.symlink_to(shard.rename(self.root / "outside"))
        with self.assertRaisesRegex(SystemExit, "symlink"):
            self.provision()
        self.assertFalse(self.marker.exists())
        self.download.assert_called_once()

    def test_reject_target_symlinks_including_ancestors_and_marker(self):
        self.provision()
        for path in (self.dest, self.target.parent, self.target, self.marker, self.target / "tokenizer", self.target / SHARD):
            with self.subTest(path=path):
                outside = path.rename(self.root / "outside")
                path.symlink_to(outside)
                with self.assertRaisesRegex(SystemExit, "symlink"):
                    self.provision()
                path.unlink()
                outside.rename(path)
        self.download.assert_called_once()

    def test_headroom_counts_all_pins(self):
        total = sum(map(len, self.payload.values()))
        with patch.object(fetch.shutil, "disk_usage", return_value=Mock(free=total + 10 * 1024**3 - 1)):
            del self.job["reserveBytes"]
            with self.assertRaisesRegex(SystemExit, "insufficient space"):
                self.provision(totalBytes=1)
            self.download.assert_not_called()
            self.provision(reserveBytes=1)
            self.assertTrue(self.marker.exists())

    def test_legacy_gguf_file(self):
        self.payload = {"a.gguf": b"gguf"}
        self.job = {"kind": "gguf-file", "repo": "r", "rev": "revA", "files": [{"name": "a.gguf"}],
                    "totalBytes": 4, "stagingDir": str(self.staging), "reserveBytes": 64,
                    "publish": {"type": "file-move", "destDir": str(self.dest), "manifestName": "ready.json"}}
        self.provision()
        self.provision()
        self.download.assert_called_once_with(repo_id="r", revision="revA", local_dir=str(self.staging),
                                              allow_patterns=["a.gguf"])
        self.assertEqual((self.dest / "a.gguf").read_bytes(), b"gguf")
        ready = json.loads((self.dest / "ready.json").read_text())
        self.assertEqual(ready["files"], [{"name": "a.gguf", "sizeBytes": 4, "sha256": hashlib.sha256(b"gguf").hexdigest()}])
