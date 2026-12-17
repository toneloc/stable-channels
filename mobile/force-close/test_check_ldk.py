import importlib.util
import pathlib
import tempfile
import unittest

spec = importlib.util.spec_from_file_location("check_ldk", pathlib.Path(__file__).with_name("check-ldk.py"))
check_ldk = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check_ldk)


def lock(version="0.3.0-rc5", checksum="a" * 64):
    return '''version = 4
[[package]]
name = "lightning"
version = "{}"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "{}"
'''.format(version, checksum)


def node_lock(version="0.3.0-rc5", checksum="a" * 64):
    return lock(version, checksum) + '''[[package]]
name = "ldk-node"
version = "0.8.0-rc.1"
dependencies = [
 "lightning {}",
]
'''.format(version)


class CheckLdkTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = pathlib.Path(self.directory.name)
        for directory in ("ios/StableChannels", "android/app", "mobile/force-close"):
            (self.root / directory).mkdir(parents=True)
        (self.root / "ios/StableChannels/project.yml").write_text('''packages:
  ldk-node:
    url: https://github.com/example/ldk-node.git
    exactVersion: "0.8.0-rc.1-sc.1"
''')
        (self.root / "android/app/build.gradle.kts").write_text('implementation("org.lightningdevkit:ldk-node-android:0.8.0-rc.1-sc.1@aar")')
        (self.root / "android/settings.gradle.kts").write_text('url = uri("https://github.com/example/ldk-node/releases/download")')
        (self.root / "mobile/force-close/Cargo.toml").write_text('lightning = { version = "=0.3.0-rc5", features = ["std"] }')
        (self.root / "Cargo.lock").write_text(lock())
        self.node_lock = self.root / "node.lock"
        self.node_lock.write_text(node_lock())

    def test_prerelease_pins_and_repository_are_read_from_both_platforms(self):
        for platform in ("ios", "android"):
            self.assertEqual(check_ldk.artifact(self.root, platform), ("https://github.com/example/ldk-node", "0.8.0-rc.1-sc.1"))
            check_ldk.check(self.root, platform, self.node_lock)

    def test_different_resolved_version_rejects_recovery_build(self):
        self.node_lock.write_text(node_lock(version="0.3.0-rc6"))
        with self.assertRaisesRegex(ValueError, "but force-close resolves"):
            check_ldk.check(self.root, "ios", self.node_lock)

    def test_same_version_with_different_checksum_is_not_a_match(self):
        self.node_lock.write_text(node_lock(checksum="b" * 64))
        with self.assertRaisesRegex(ValueError, "but force-close resolves"):
            check_ldk.check(self.root, "android", self.node_lock)

    def test_git_package_without_registry_checksum_is_rejected(self):
        with self.assertRaisesRegex(ValueError, "checksummed registry"):
            check_ldk.lightning_identity('[[package]]\nname = "lightning"\nversion = "0.3.0-rc5"\nsource = "git+https://example.com/ldk"\n')

    def test_ambiguous_mobile_dependency_is_rejected(self):
        with self.assertRaisesRegex(ValueError, "exactly one"):
            check_ldk.lightning_identity(lock() + lock(version="0.3.0-rc6"))

    def test_uses_node_dependency_not_old_migration_test_dependency(self):
        self.node_lock.write_text(node_lock() + lock(version="0.2.0"))
        check_ldk.check(self.root, "ios", self.node_lock)


if __name__ == "__main__":
    unittest.main()
