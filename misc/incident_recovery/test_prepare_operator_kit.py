import hashlib
import json
from pathlib import Path
import tarfile
import tempfile
import unittest
from unittest.mock import patch

import prepare_operator_kit as kit


class OperatorKitTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.src = self.root / "spec.json"
        self.old = {"bootNodes": ["old-one", "old-two"], "forkId": "retained", "genesis": {}}
        self.src.write_text(json.dumps(self.old))
        self.current = dict(self.old, bootNodes=(kit.ROOT / "node/chain_spec/recovery-bootnodes.txt").read_text().splitlines())
        self.digest = hashlib.sha256(json.dumps(self.current).encode()).hexdigest()

    def test_only_bootnodes_change(self):
        with patch.object(kit, "V71_SHA256", kit.sha(self.src)):
            updated = kit.release_spec(self.src, self.digest)
        self.assertEqual(json.loads(updated), self.current)
        self.src.write_bytes(updated)
        self.assertEqual(kit.release_spec(self.src, self.digest), updated)

    def test_reject_unpinned_file_and_changed_fork(self):
        with self.assertRaises(ValueError):
            kit.release_spec(self.src, self.digest)
        self.src.write_text(json.dumps(dict(self.current, forkId="other")))
        with self.assertRaises(ValueError):
            kit.release_spec(self.src, self.digest)

    def test_reproducible_archive(self):
        directory = self.root / "kit"
        directory.mkdir()
        (directory / "sora-recovery").write_text("example")
        first, second = self.root / "a.gz", self.root / "b.gz"
        kit.pack(directory, first)
        (directory / "sora-recovery").touch()
        kit.pack(directory, second)
        self.assertEqual(kit.sha(first), kit.sha(second))
        with tarfile.open(first) as archive:
            self.assertEqual(archive.getmember("kit/sora-recovery").mode, 0o755)


class LauncherTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.base = self.root / "empty base"
        self.base.mkdir()
        self.launcher = self.root / "sora-recovery"
        original = kit.HERE / "operator_kit" / "sora-recovery"
        source = original.read_text()
        pins = kit.pins(original)
        (self.root / kit.BUNDLE_NAME).mkdir()
        for key, path in {
            "NODE_SHA256": self.root / "framenode",
            "SPEC_SHA256": self.root / kit.SPEC_NAME,
            "BUNDLE_SHA256": self.root / kit.BUNDLE_NAME / "BUNDLE.json",
        }.items():
            path.write_text("test fixture " + key)
            source = source.replace(key + "=" + pins[key], key + "=" + kit.sha(path))
        (self.root / "framenode").chmod(0o755)
        self.launcher.write_text(source)

    def dry_run(self, *options):
        import subprocess
        return subprocess.run(
            ["bash", str(self.launcher), "run", "--base-path", str(self.base), "--print", *options],
            capture_output=True, text=True,
        )

    def test_clean_full_node_and_no_signing(self):
        result = self.dry_run("--full-node", "--sync", "full")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(kit.SPEC_NAME, result.stdout)
        self.assertNotIn("--validator", result.stdout)
        self.assertNotIn("feeder:", result.stdout)
        self.assertFalse(list(self.base.iterdir()))

    def test_validator_needs_recovery_database(self):
        self.assertIn("no recovery database", self.dry_run().stderr)

    def test_no_spec_override(self):
        self.assertNotEqual(self.dry_run("--full-node", "--chain", "main").returncode, 0)

    def test_print_omits_inline_identity(self):
        for options in (["--node-key", "testvalue"], ["--node-key=testvalue"]):
            result = self.dry_run("--full-node", *options)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertNotIn("testvalue", result.stdout)

    def test_modified_inputs_fail_before_launch(self):
        for name in ("framenode", kit.SPEC_NAME, kit.BUNDLE_NAME + "/BUNDLE.json"):
            path = self.root / name
            saved = path.read_bytes()
            path.write_bytes(saved + b"x")
            self.assertNotEqual(self.dry_run("--full-node").returncode, 0)
            path.write_bytes(saved)
