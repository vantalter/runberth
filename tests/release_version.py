import importlib.util
from pathlib import Path
import tempfile
import unittest

ROOT = Path(__file__).resolve().parent.parent
spec = importlib.util.spec_from_file_location("prepare_release", ROOT / "scripts/prepare-release.py")
release = importlib.util.module_from_spec(spec)
spec.loader.exec_module(release)


class ReleaseVersion(unittest.TestCase):
    def test_stable_and_candidate_versions(self):
        for tag in ("v1.2.3", "v1.2.3-rc.1", "v1.2.3-rc.10"):
            with tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                (root / "Cargo.toml").write_text('[workspace.package]\nversion = "1.2.3"\n')
                original = ''.join('[[package]]\nname = "' + name + '"\nversion = "1.2.3"\n' for name in ("runberth", "runberth-app", "unrelated"))
                (root / "Cargo.lock").write_text(original)
                release.prepare(root, tag)
                self.assertIn('version = "' + tag[1:] + '"', (root / "Cargo.toml").read_text())
                self.assertEqual((root / "Cargo.lock").read_text().count('version = "' + tag[1:] + '"'), 3 if tag == "v1.2.3" else 2)
                self.assertIn('name = "unrelated"\nversion = "1.2.3"', (root / "Cargo.lock").read_text())
                release.prepare(root, tag)  # Repeated preparation is harmless.

    def test_invalid_tag_leaves_files_unchanged(self):
        for tag in ("v9.0.0", "v1.2.3-rc.1junk", "1.2.3"):
            with tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                original = '[workspace.package]\nversion = "1.2.3"\n'
                (root / "Cargo.toml").write_text(original)
                (root / "Cargo.lock").write_text("")
                with self.assertRaises(ValueError):
                    release.prepare(root, tag)
                self.assertEqual((root / "Cargo.toml").read_text(), original)


if __name__ == "__main__":
    unittest.main()
