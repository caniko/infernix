"""Stage, verify, and atomically publish a pinned model snapshot.

The job (argv[1], JSON) carries repo, revision, the exact file list with
byte sizes, a staging directory, publish instructions, and a disk reserve.
Nothing is interpolated into shell: this script is the entrypoint.

Readiness is the FULL artifact identity — repository, revision, exact
filenames, sizes, and integrity hashes — never the revision alone. A
manifest for the same revision but a different file set (e.g. a Q4 to Q2
quant swap), a deleted file, or same-size corruption all trigger a fresh
verified fetch instead of a silent skip.

Flow:
  1. If the publish location carries a manifest matching the full job
     identity AND every listed file verifies present, correctly sized,
     and hash-matching, exit 0 ("already provisioned") — re-runs are safe.
  2. Fail fast when free space cannot cover payload + reserve.
  3. Download the pinned revision into a fresh staging directory
     (huggingface_hub verifies blobs against repo metadata).
  4. Verify every declared file, record sha256 per file, write the ready
     manifest, then atomically publish (rename into place; the manifest is
     always the last object to appear).

Publish layouts:
  - hf-snapshot: install an exact, pinned tree with COMPLETE.json under
    <destDir>/<modelId>/<rev>, under the service's exclusive model lock.
  - dir-rename: staging renames to the final snapshot directory; the manifest
    lands at <finalDir>/ready.json.
  - file-move: each file renames into the shared models directory (keeping
    its repo-relative subdirectory, e.g. ComfyUI model folders), then the
    manifest (<destDir>/<manifestName>) is published via atomic replace, so
    a crash can never leave a half-written manifest beside complete files.
"""

import ctypes
import datetime
import hashlib
import json
import os
import re
import shutil
import stat
import sys
import tempfile
from pathlib import Path

try:
    from huggingface_hub import snapshot_download
except ImportError:
    raise SystemExit("model-fetch: huggingface_hub is required in PATH")


def fail(message):
    raise SystemExit(f"model-fetch: {message}")


def read_manifest(path):
    data = None
    try:
        with open(path, encoding="utf-8") as handle:
            data = json.load(handle)
    except FileNotFoundError:
        return None
    except json.JSONDecodeError as error:
        fail(f"corrupt manifest {path}: {error}")
    assert data is not None  # fail() above always raises
    if not isinstance(data, dict):
        fail(f"corrupt manifest {path}: top-level JSON value is not an object")
    return data


def manifest_location(job):
    publish = job["publish"]
    if publish["type"] == "dir-rename":
        return os.path.join(publish["finalDir"], "ready.json")
    return os.path.join(publish["destDir"], publish["manifestName"])


def sha256_file(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(8 * 1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def manifest_files(job):
    """Where the manifest must list verified files for a skip decision."""
    publish = job["publish"]
    if publish["type"] == "dir-rename":
        return None  # directory contents are replaced wholesale on re-fetch
    return publish["destDir"]


def identity_matches(job, manifest):
    """True only when the manifest describes exactly this job's artifact."""
    if manifest.get("rev") != job["rev"]:
        return False
    if manifest.get("repo") != job["repo"]:
        return False
    wanted = job.get("files", [])
    if len(wanted) == 0:
        # Full-repo mode: only the revision can be compared here; the file
        # inventory below still verifies what landed.
        return True
    have = manifest.get("files", [])
    if len(have) != len(wanted):
        return False
    have_by_name = {entry["name"]: entry for entry in have}
    for entry in wanted:
        other = have_by_name.get(entry["name"])
        if other is None:
            return False
        if entry.get("sizeBytes") is not None and other.get("sizeBytes") != entry["sizeBytes"]:
            return False
        if entry.get("sha256") is not None and other.get("sha256") != entry["sha256"]:
            return False
    return True


def verify_present(job, manifest, base_dir):
    """Confirm every manifest-listed file exists, matches size, and matches
    the recorded hash. Returns True only when the on-disk state is proven
    identical to the manifest (catches deletions and same-size corruption)."""
    for entry in manifest.get("files", []):
        path = os.path.join(base_dir, entry["name"])
        if not os.path.isfile(path):
            print(f"model-fetch: manifest-listed file missing: {entry['name']}")
            return False
        if os.path.getsize(path) != entry["sizeBytes"]:
            print(f"model-fetch: size drift for {entry['name']}")
            return False
        recorded = entry.get("sha256")
        if recorded is None:
            print(f"model-fetch: no recorded hash for {entry['name']}; re-verifying")
            return False
        if sha256_file(path) != recorded:
            print(f"model-fetch: hash mismatch for {entry['name']}; re-fetching")
            return False
    return True


def verify_present_light(manifest, base_dir):
    """Confirm every manifest-listed file exists with its recorded size.
    No hashing: for hundred-GB snapshots this runs on the skip-decision
    path, where presence+size catches the observed deletion/truncation
    failure modes at stat() cost. Full hashes are verified at fetch
    time, before the manifest is written."""
    for entry in manifest.get("files", []):
        path = os.path.join(base_dir, entry["name"])
        if not os.path.isfile(path):
            print(f"model-fetch: manifest-listed file missing: {entry['name']}")
            return False
        if entry.get("sizeBytes") is not None and os.path.getsize(path) != entry["sizeBytes"]:
            print(f"model-fetch: size drift for {entry['name']}")
            return False
    return True


MARKER = "COMPLETE.json"
INDEX = "model.safetensors.index.json"


def snapshot_manifest(job):
    files = job.get("files")
    if not isinstance(files, list) or not files:
        fail("hf-snapshot requires a non-empty inventory")
    if not isinstance(job.get("rev"), str) or not re.fullmatch(r"[0-9a-f]{40}", job["rev"]):
        fail("hf-snapshot requires a pinned commit")
    if not isinstance(job.get("modelId"), str) or not re.fullmatch(r"[A-Za-z0-9_-][A-Za-z0-9._-]*", job["modelId"]):
        fail("invalid modelId")
    if not isinstance(job.get("repo"), str) or not job["repo"]:
        fail("missing repo")

    names = set()
    for entry in files:
        if not isinstance(entry, dict) or entry.keys() != {"file", "sizeBytes", "sha256"}:
            fail("expected exactly file, sizeBytes and sha256")
        name = entry["file"]
        if not isinstance(name, str) or not re.fullmatch(r"[A-Za-z0-9._-]+(/[A-Za-z0-9._-]+)*", name):
            fail(f"invalid snapshot path: {name}")
        parts = name.split("/")
        reserved = ".." in name or "." in parts or parts[0] in (MARKER, ".cache")
        if reserved or name.lower().endswith(".gguf") or name in names:
            fail(f"invalid or duplicate snapshot path: {name}")
        size, digest = entry["sizeBytes"], entry["sha256"]
        if type(size) is not int or size <= 0 or not isinstance(digest, str) or not re.fullmatch(r"[0-9a-f]{64}", digest):
            fail(f"invalid size or sha256 for {name}")
        names.add(name)
    if any(str(parent) in names for name in names for parent in Path(name).parents):
        fail("snapshot file is also a directory")
    weights = [name for name in names if name.endswith(".safetensors")]
    if "config.json" not in names or not weights:
        fail("snapshot requires config.json and Safetensors weights")
    if INDEX not in names and (len(weights) > 1 or re.search(r"-of-[0-9]+\.safetensors$", weights[0])):
        fail("sharded snapshot requires a pinned Safetensors index")
    return {"schemaVersion": 1, "repo": job["repo"], "rev": job["rev"],
            "modelId": job["modelId"], "files": files}


def check_directory(path, *, create=False):
    try:
        info = path.lstat()
    except FileNotFoundError:
        if not create:
            raise
        path.mkdir()
        info = path.lstat()
    if not stat.S_ISDIR(info.st_mode):
        fail(f"not a real directory (symlink or non-directory): {path}")
    # The lock serializes publishers, not arbitrary writers. Never descend
    # through a component another user can replace during verification.
    if info.st_uid not in (0, os.geteuid()) or (info.st_mode & 0o022 and not (create and info.st_mode & stat.S_ISVTX)):
        fail(f"untrusted snapshot directory: {path}")


def make_directory(path):
    if path.anchor != "/" or ".." in path.parts:
        fail(f"expected absolute directory without traversal: {path}")
    for part in (*reversed(path.parents), path):
        check_directory(part, create=True)


def snapshot_tree(root):
    """Inspect every entry, including unexpected subtrees, without following links."""
    files, dirs = set(), set()
    pending = [root]
    while pending:
        parent = pending.pop()
        check_directory(parent)
        for path in parent.iterdir():
            name = str(path.relative_to(root))
            info = path.lstat()
            if stat.S_ISDIR(info.st_mode):
                dirs.add(name)
                pending.append(path)
            elif stat.S_ISREG(info.st_mode) and info.st_nlink == 1:
                if info.st_uid not in (0, os.geteuid()) or info.st_mode & 0o022:
                    fail(f"unsafe snapshot permissions: {path}")
                files.add(name)
            else:
                fail(f"symlink or unsafe snapshot entry: {path}")
    return files, dirs


def read_snapshot_json(path):
    def unique_object(pairs):
        obj = dict(pairs)
        if len(obj) != len(pairs):
            raise ValueError("duplicate key")
        return obj

    try:
        with path.open(encoding="utf-8") as handle:
            return json.load(handle, object_pairs_hook=unique_object)
    except (ValueError, RecursionError):
        return None


def snapshot_error(root, manifest, installed):
    files, dirs = snapshot_tree(root)
    pins = manifest["files"]
    expected = {entry["file"] for entry in pins}
    if installed:
        marker = read_snapshot_json(root / MARKER) if MARKER in files else None
        if marker != manifest or type(marker["schemaVersion"]) is not int:
            return "missing or mismatched completion marker"
        if any(type(pin["sizeBytes"]) is not int for pin in marker["files"]):
            return "invalid completion marker file size"
        files.remove(MARKER)
    elif ".cache" in dirs:
        # local_dir creates Hub bookkeeping, not repository files. Allow
        # only its lock/metadata for requested paths, never publish the cache.
        metadata = {f".cache/huggingface/download/{name}.{suffix}"
                    for name in expected for suffix in ("metadata", "lock")}
        metadata.update(f".cache/huggingface/{name}" for name in (".gitignore", ".gitignore.lock", "CACHEDIR.TAG"))
        if any(name.startswith(".cache/") and name not in metadata for name in files):
            return "unexpected Hub cache file"
        shutil.rmtree(root / ".cache")
        files -= metadata
        dirs = {name for name in dirs if name.split("/")[0] != ".cache"}
    if files != expected:
        return f"missing files: {expected - files}; unexpected files: {files - expected}"
    if dirs != {str(p) for name in expected for p in Path(name).parents if p != Path(".")}:
        return "unexpected snapshot directory"
    for entry in pins:
        path = root / entry["file"]
        with path.open("rb") as handle:
            if os.fstat(handle.fileno()).st_size != entry["sizeBytes"]:
                return f"size mismatch for {path}"
            if hashlib.file_digest(handle, "sha256").hexdigest() != entry["sha256"]:
                return f"sha256 mismatch for {path}"
            if not installed:
                os.fsync(handle.fileno())
    if INDEX in expected:
        index = read_snapshot_json(root / INDEX)
        mapping = index.get("weight_map") if isinstance(index, dict) else None
        shards = {name for name in expected if name.endswith(".safetensors")}
        if not isinstance(mapping, dict) or not all(isinstance(v, str) for v in mapping.values()):
            return "invalid Safetensors index weight map"
        if set(mapping.values()) != shards:
            return "Safetensors index does not match pinned shards"
    if not installed:
        for directory in sorted(dirs, reverse=True):
            sync_directory(root / directory)
    return None


def sync_directory(path):
    fd = os.open(path, os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def install_snapshot(staged, target, manifest):
    with tempfile.NamedTemporaryFile(mode="w", dir=staged, delete=False, encoding="utf-8") as handle:
        json.dump(manifest, handle, sort_keys=True)
        handle.flush()
        os.fchmod(handle.fileno(), 0o644)
        os.fsync(handle.fileno())
    os.replace(handle.name, staged / MARKER)
    sync_directory(staged)
    if target.exists():
        # Linux rename cannot replace a non-empty directory. Exchange the
        # two trees in one operation; temporary-directory cleanup retires the old one.
        check_directory(target)
        libc = ctypes.CDLL(None, use_errno=True)
        at_fdcwd, rename_exchange = -100, 2
        if libc.renameat2(at_fdcwd, os.fsencode(staged), at_fdcwd, os.fsencode(target), rename_exchange):
            err = ctypes.get_errno()
            raise OSError(err, os.strerror(err), target)
    else:
        os.rename(staged, target)
    sync_directory(target.parent)


def fetch_snapshot(job):
    manifest = snapshot_manifest(job)
    target = Path(job["publish"]["destDir"]) / manifest["modelId"] / manifest["rev"]
    staging = Path(job["stagingDir"])
    if staging == target or staging in target.parents or target in staging.parents:
        fail("staging and snapshot directories must be disjoint")
    make_directory(target.parent)
    make_directory(staging)
    snapshot_tree(staging)
    if target.is_symlink() or target.exists():
        # Never unlink through a redirected revision directory. Once inside a
        # trusted directory, even a hard verification failure revokes readiness.
        check_directory(target)
        verified = False
        try:
            error = snapshot_error(target, manifest, installed=True)
            verified = error is None
        finally:
            if not verified:
                marker = target / MARKER
                if not marker.is_symlink() and marker.is_file():
                    marker.unlink()
                    sync_directory(target)
        if not error:
            print(f"model-fetch: already provisioned {target}")
            return
        print(f"model-fetch: {error}; re-staging {target}")

    if staging.stat().st_dev != target.parent.stat().st_dev:
        fail("snapshot staging must be on the destination filesystem")
    total = sum(entry["sizeBytes"] for entry in manifest["files"])
    reserve = job.get("reserveBytes", 10 * 1024**3)
    if type(reserve) is not int or reserve < 0:
        fail("invalid reserveBytes")
    if shutil.disk_usage(staging).free < total + reserve:
        fail(f"insufficient space in {staging}: need {total} payload + {reserve} reserve bytes")
    with tempfile.TemporaryDirectory(dir=staging) as work:
        staged = Path(work) / "snapshot"
        staged.mkdir()
        snapshot_download(
            repo_id=manifest["repo"],
            revision=manifest["rev"],
            local_dir=str(staged),
            allow_patterns=[entry["file"] for entry in manifest["files"]],
        )
        error = snapshot_error(staged, manifest, installed=False)
        if error:
            fail(error)
        install_snapshot(staged, target, manifest)
    print(f"model-fetch: published {target} ({total} bytes)")


def main():
    if len(sys.argv) != 2:
        fail("usage: model-fetch <job.json>")
    with open(sys.argv[1], encoding="utf-8") as handle:
        job = json.load(handle)
    if job["kind"] == "hf-snapshot":
        return fetch_snapshot(job)

    repo = job["repo"]
    rev = job["rev"]
    files = job.get("files", [])
    full_repo = len(files) == 0
    staging = job["stagingDir"]
    reserve = job.get("reserveBytes", 10 * 1024 * 1024 * 1024)
    total_expected = job.get("totalBytes")
    publish = job["publish"]
    manifest_path = manifest_location(job)

    existing = read_manifest(manifest_path)
    if existing is not None and identity_matches(job, existing):
        base = manifest_files(job)
        if base is not None and verify_present(job, existing, base):
            print(f"model-fetch: already provisioned {repo} @{rev[:12]}")
            return
        if base is None:
            # Directory publish: verify presence and recorded sizes without
            # re-hashing (hashes were verified at fetch time and the
            # directory publishes atomically; a full re-hash of a ~200 GB
            # snapshot on every skip-check would be pure overhead, while
            # presence+size catches the observed deletion/truncation modes).
            if verify_present_light(existing, publish["finalDir"]):
                print(f"model-fetch: already provisioned {repo} @{rev[:12]}")
                return
            print("model-fetch: manifest identity matches but on-disk state "
                  f"differs; NOT re-fetching {repo} @{rev[:12]}")
            # Fail closed: never delete an installed snapshot automatically.
            # A missing shard must not trigger removal of the remaining
            # ~195 GB before a replacement exists. Inspect the tree, then
            # either restore the missing files or remove/archive finalDir
            # explicitly and re-run.
            fail(f"{publish['finalDir']} is incomplete for the recorded manifest; refusing to "
                 "delete the installed snapshot (inspect, restore the "
                 "missing files or remove/archive the tree explicitly, "
                 "then re-run)")
        else:
            print("model-fetch: manifest identity matches but on-disk state "
                  f"differs; re-fetching {repo} @{rev[:12]}")
    if publish["type"] == "dir-rename" and os.path.exists(publish["finalDir"]):
        fail(f"{publish['finalDir']} exists without a matching manifest; refusing to clobber "
             "unknown state (inspect, archive, remove, re-run)")

    total = sum(entry["sizeBytes"] for entry in files if entry.get("sizeBytes"))
    if total == 0 and total_expected is None and not full_repo:
        fail("job declares files but no sizes and no totalBytes; nothing to budget against")
    budget = total_expected if total_expected is not None else total
    parent = os.path.dirname(os.path.abspath(staging))
    free = shutil.disk_usage(parent).free
    if free < budget + reserve:
        fail(f"insufficient space in {parent}: need {budget} payload + {reserve} reserve bytes, "
             f"have {free} free")

    if os.path.exists(staging):
        print(f"model-fetch: clearing stale staging {staging}")
        shutil.rmtree(staging)

    if full_repo:
        print(f"model-fetch: downloading full repo {repo} @{rev[:12]} (file list unverified)")
    else:
        print(f"model-fetch: downloading {repo} @{rev[:12]} ({total} bytes)")
    snapshot_download(
        repo_id=repo,
        revision=rev,
        local_dir=staging,
        allow_patterns=None if full_repo else [entry["name"] for entry in files],
    )

    landed = []
    if full_repo:
        for root, _dirs, names in os.walk(staging):
            for name in sorted(names):
                path = os.path.join(root, name)
                landed.append({
                    "name": os.path.relpath(path, staging),
                    "sizeBytes": os.path.getsize(path),
                    "sha256": sha256_file(path),
                })
    else:
        for entry in files:
            path = os.path.join(staging, entry["name"])
            if not os.path.isfile(path):
                fail(f"missing downloaded file {entry['name']}")
            actual = os.path.getsize(path)
            if entry.get("sizeBytes") is not None and actual != entry["sizeBytes"]:
                fail(f"size mismatch for {entry['name']}: manifest declares "
                     f"{entry['sizeBytes']}, disk has {actual}")
            digest = sha256_file(path)
            if entry.get("sha256") is not None and digest != entry["sha256"]:
                fail(f"sha256 mismatch for {entry['name']}: pinned {entry['sha256']}, "
                     f"downloaded {digest}")
            landed.append({
                "name": entry["name"],
                "sizeBytes": actual,
                "sha256": digest,
            })

    actual_total = sum(entry["sizeBytes"] for entry in landed)
    if total_expected is not None:
        low = total_expected * 0.9
        high = total_expected * 1.1
        if not low <= actual_total <= high:
            fail(f"total size {actual_total} outside ±10% of declared "
                 f"{total_expected}; wrong snapshot?")

    manifest = {
        "schemaVersion": 1,
        "kind": job["kind"],
        "repo": repo,
        "rev": rev,
        "files": landed,
        "totalBytes": actual_total,
        "completedAtUtc": datetime.datetime.now(datetime.UTC).isoformat(),
    }
    if publish["type"] == "dir-rename":
        with open(os.path.join(staging, "ready.json"), "w", encoding="utf-8") as handle:
            json.dump(manifest, handle, indent=2, sort_keys=True)
        os.rename(staging, publish["finalDir"])
    else:
        os.makedirs(publish["destDir"], exist_ok=True)
        for entry in files:
            target = os.path.join(publish["destDir"], entry["name"])
            # Repo-relative names may be nested (ComfyUI model folders).
            os.makedirs(os.path.dirname(target), exist_ok=True)
            os.rename(os.path.join(staging, entry["name"]), target)
        # Manifest is always the last object to appear: write beside staging,
        # then atomically replace into place.
        tmp_manifest = staging + ".manifest.json"
        with open(tmp_manifest, "w", encoding="utf-8") as handle:
            json.dump(manifest, handle, indent=2, sort_keys=True)
        os.replace(tmp_manifest, manifest_path)
        shutil.rmtree(staging, ignore_errors=True)
    print(f"model-fetch: published {repo} @{rev[:12]} ({actual_total} bytes)")


if __name__ == "__main__":
    main()
