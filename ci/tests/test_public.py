import importlib.util
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]


def module(name, file):
    spec = importlib.util.spec_from_file_location(name, file)
    result = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(result)
    return result


public = module('public_ci', ROOT / 'ci/public.py')
build = module('public_build', ROOT / 'build_script/build.py')


class PublicTests(unittest.TestCase):
    def fixture(self, folder):
        root = Path(folder) / 'checkout'
        shutil.copytree(ROOT / '.github/fixtures', root / '.github/fixtures')
        return root

    def test_standalone_and_idempotent_prepare(self):
        with tempfile.TemporaryDirectory() as folder:
            root = self.fixture(folder)
            public.prepare(root)
            public.prepare(root)
            self.assertTrue((root.parent / 'data/Cargo.toml').is_file())
            self.assertTrue((root.parent / 'ai/dominoes/src/embedded/mod.rs').is_file())

    def test_copy_fallback_without_symlink_privilege(self):
        with tempfile.TemporaryDirectory() as folder:
            root = self.fixture(folder)
            with patch.object(Path, 'symlink_to', side_effect=OSError('no privilege')):
                public.prepare(root)
            self.assertFalse((root.parent / 'data').is_symlink())
            self.assertTrue((root.parent / 'data/Cargo.toml').is_file())

    def test_existing_sibling_not_overwritten(self):
        with tempfile.TemporaryDirectory() as folder:
            root = self.fixture(folder)
            (root.parent / 'data').mkdir()
            existing = root.parent / 'data/Cargo.toml'
            existing.write_text('private crate')
            public.prepare(root)
            self.assertEqual(existing.read_text(), 'private crate')

    def test_invalid_sibling_rejected_before_mutation(self):
        with tempfile.TemporaryDirectory() as folder:
            root = self.fixture(folder)
            (root.parent / 'runtime_common').mkdir()
            with self.assertRaises(ValueError):
                public.prepare(root)
            self.assertFalse((root.parent / 'data').exists())

    def test_public_feature_boundary(self):
        public.check()
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            workflow = root / '.github/workflows/ci.yml'
            workflow.parent.mkdir(parents=True)
            workflow.write_text('cargo test --all-features')
            with self.assertRaises(ValueError):
                public.check(root)
            workflow.write_text('\n'.join(f'cargo {command} --no-default-features --features official_server'
                                          for command in ('test', 'clippy', 'build')))
            public.check(root)
            workflow.write_text('cargo test --no-default-features --features official')
            with self.assertRaises(ValueError):
                public.check(root)

    def test_build_success_and_failure_preserve_output(self):
        for fail_at in (None, 1, 2, 3):
            with self.subTest(fail_at=fail_at), tempfile.TemporaryDirectory() as folder:
                root = Path(folder)
                output, cache = root / 'output', root / 'cache'
                output.mkdir()
                for service in ('official_server', 'ws_server', 'p2p'):
                    (output / service).write_text('old-' + service)
                (output / 'user-notes').write_text('preserve')
                calls = []
                def run(command, *, environment=None):
                    calls.append(command)
                    if len(calls) == fail_at:
                        raise subprocess.CalledProcessError(1, command)
                    service = command[command.index('--bin') + 1]
                    artifact = cache / 'linux' / build.TARGET / 'release' / service
                    artifact.parent.mkdir(parents=True, exist_ok=True)
                    artifact.write_text(service)
                with patch.object(build, 'public_prepare'), patch.object(build, 'run', side_effect=run), patch.object(build.shutil, 'which', return_value='musl-gcc'), patch.dict(os.environ, {'OUTPUT_DIR': str(output), 'BUILD_DIR': str(cache)}):
                    if fail_at:
                        with self.assertRaises(subprocess.CalledProcessError):
                            build.server()
                        for service in ('official_server', 'ws_server', 'p2p'):
                            self.assertEqual((output / service).read_text(), 'old-' + service)
                    else:
                        build.server()
                        for service in ('official_server', 'ws_server', 'p2p'):
                            self.assertEqual((output / service).read_text(), service)
                self.assertEqual((output / 'user-notes').read_text(), 'preserve')
                self.assertTrue(all('--no-default-features' in command for command in calls))
                self.assertTrue(all(command[1] == 'rustc' and command[-5:] == ['--', '-C', 'target-feature=+crt-static', '-C', 'relocation-model=static'] for command in calls))
                self.assertFalse(list(output.glob('.ws-build-*')))

    def test_help(self):
        for file in (ROOT / 'ci/public.py', ROOT / 'build_script/build.py'):
            result = subprocess.run([sys.executable, str(file)], capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn('usage:', result.stdout)
