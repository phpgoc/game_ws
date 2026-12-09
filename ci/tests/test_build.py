import contextlib
import importlib.util
import io
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
import zipfile
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, file)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


build = load('ws_build_matrix', ROOT / 'build_script/build.py')
deps = load('ws_build_deps_test', ROOT / 'build_script/deps.py')


class HostTests(unittest.TestCase):
    def setUp(self):
        # 清空工具链变量时仍保留一个明确的 HOME；Windows 的 pathlib 依赖 USERPROFILE。
        home = patch.object(Path, 'home', return_value=Path.home())
        home.start()
        self.addCleanup(home.stop)


class BuildTests(HostTests):
    def test_cli_requires_android_game_and_rejects_unknown_inputs(self):
        for arguments in (['android'], ['server', 'macos'], ['android', 'official_server', '--abis', 'bad'],
                          ['android', 'official_server', '--abis', 'x86_64,x86_64'], ['docker', 'windows']):
            with self.subTest(arguments=arguments), contextlib.redirect_stderr(io.StringIO()):
                with patch.object(build, 'run') as run, self.assertRaises(SystemExit) as error:
                    build.main(arguments)
                self.assertEqual(error.exception.code, 2)
                run.assert_not_called()

    def test_legacy_server_default_and_explicit_arm(self):
        with patch.object(build, 'server') as server:
            build.main(['server'])
            build.main(['server', 'linux-arm64'])
        self.assertEqual([call.args for call in server.call_args_list], [('linux-x86_64',), ('linux-arm64',)])

    def test_windows_cross_build_is_rejected_before_mutation(self):
        with patch.object(build.platform, 'system', return_value='Linux'), patch.object(build, 'public_prepare') as prepare:
            with self.assertRaisesRegex(ValueError, 'Windows host'):
                build.server('windows')
        prepare.assert_not_called()

    def test_server_targets_select_toolchain_and_archive(self):
        for host, target, linker in (('Linux', 'linux-x86_64', 'musl-gcc'),
                                      ('Linux', 'linux-arm64', None),
                                      ('Darwin', 'linux-x86_64', None),
                                      ('Windows', 'linux-arm64', None),
                                      ('Windows', 'windows', None)):
            with self.subTest(host=host, target=target), tempfile.TemporaryDirectory() as folder:
                root = Path(folder)
                output, cache = root / 'output', root / 'cache'
                def which(name, **kwargs):
                    return 'cargo-zigbuild' if name == 'cargo-zigbuild' else linker
                def compile(command, *, environment):
                    binary = command[command.index('--bin') + 1] + ('.exe' if target == 'windows' else '')
                    artifact = Path(environment['CARGO_TARGET_DIR']) / build.TARGETS[target] / 'release' / binary
                    artifact.parent.mkdir(parents=True, exist_ok=True)
                    artifact.write_text(binary)
                with patch.object(build.platform, 'system', return_value=host), patch.object(build.shutil, 'which', side_effect=which), patch.object(build, 'public_prepare'), patch.object(build, 'run', side_effect=compile) as run, patch.dict(os.environ, {'OUTPUT_DIR': str(output), 'BUILD_DIR': str(cache)}, clear=True):
                    build.server(target)
                command = run.call_args.args[0]
                self.assertIn('--no-default-features', command)
                self.assertEqual(command[1], 'rustc' if linker or target == 'windows' else 'zigbuild')
                if target == 'windows':
                    self.assertIn('target-feature=+crt-static', command)
                    self.assertNotIn('relocation-model=static', command)
                destination = output if target == 'linux-x86_64' else output / ('windows-x86_64' if target == 'windows' else target)
                self.assertEqual({p.name for p in destination.iterdir()}, {s + ('.exe' if target == 'windows' else '') for s in build.SERVICES})

    def test_server_all_respects_host(self):
        # 验证 CLI 的 all 展开和实际各目标编译次数，不把 Windows 交叉编译混入 Unix。
        original = build.server
        for host, expected in (('Linux', ['linux-x86_64', 'linux-arm64']),
                               ('Windows', ['linux-x86_64', 'linux-arm64', 'windows'])):
            with patch.object(build.platform, 'system', return_value=host), patch.object(build, 'server') as server:
                original('all')
            self.assertEqual([call.args[0] for call in server.call_args_list], expected)

    def test_android_all_archives_each_game_on_all_hosts(self):
        for host in ('Linux', 'Darwin', 'Windows'):
            with self.subTest(host=host), tempfile.TemporaryDirectory() as folder:
                root = Path(folder)
                def compile(command, **kwargs):
                    game = next(item.split('=', 1)[1] for item in command if str(item).startswith('-Pgame='))
                    artifact = root / 'android/app/build/outputs/apk/debug/app-debug.apk'
                    artifact.parent.mkdir(parents=True, exist_ok=True)
                    artifact.write_text(game)
                with patch.object(build, 'ROOT', root), patch.object(build.platform, 'system', return_value=host), patch.object(build, 'public_prepare'), patch.object(build.shutil, 'which', return_value='cargo.exe' if host == 'Windows' else 'cargo'), patch.object(build, 'run', side_effect=compile) as run, patch.dict(os.environ, {}, clear=True):
                    build.android('all')
                self.assertEqual(run.call_count, len(build.GAMES))
                for game in build.GAMES:
                    self.assertEqual((root / 'build_script/output/android' / (game + '.apk')).read_text(), game)
                self.assertTrue(str(run.call_args.args[0][0]).endswith('gradlew.bat' if host == 'Windows' else 'gradlew'))

    def test_android_failure_preserves_archive_and_rejects_stale_apk(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            previous = root / 'build_script/output/android/official_server.apk'
            previous.parent.mkdir(parents=True)
            previous.write_text('old')
            stale = root / 'android/app/build/outputs/apk/debug/app-debug.apk'
            stale.parent.mkdir(parents=True)
            stale.write_text('other game')
            with patch.object(build, 'ROOT', root), patch.object(build, 'public_prepare'), patch.object(build.shutil, 'which', return_value='cargo'), patch.object(build, 'run'), patch.dict(os.environ, {}, clear=True):
                with self.assertRaisesRegex(ValueError, 'Expected one'):
                    build.android('official_server')
            self.assertEqual(previous.read_text(), 'old')

    def test_android_unsigned_release_has_explicit_name(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            def compile(command, **kwargs):
                self.assertIn(':app:assembleRelease', command)
                self.assertIn('-PrustAbis=arm64-v8a', command)
                artifact = root / 'android/app/build/outputs/apk/release/app-release-unsigned.apk'
                artifact.parent.mkdir(parents=True)
                artifact.write_text('release')
            with patch.object(build, 'ROOT', root), patch.object(build, 'public_prepare'), patch.object(build.shutil, 'which', return_value='cargo'), patch.object(build, 'run', side_effect=compile), patch.dict(os.environ, {}, clear=True):
                build.android('official_server', ('arm64-v8a',), True)
            self.assertEqual((root / 'build_script/output/android/official_server-release-unsigned.apk').read_text(), 'release')

    def test_docker_arm_and_android_export_expected_files(self):
        for target in ('linux-arm64', 'android'):
            with self.subTest(target=target), tempfile.TemporaryDirectory() as folder:
                root = Path(folder)
                def compile(command, **kwargs):
                    directory = Path(command[command.index('--output') + 1].split('dest=', 1)[1])
                    for name in ('official_server.apk',) if target == 'android' else build.SERVICES:
                        (directory / name).write_text(name)
                with patch.object(build, 'ROOT', root), patch.object(build, 'run', side_effect=compile), patch.dict(os.environ, {}, clear=True):
                    build.docker(target, 'official_server')
                self.assertTrue((root / 'build_script/output' / target / ('official_server.apk' if target == 'android' else 'ws_server')).is_file())

    def test_android_sdk_is_reused_from_gradle_properties(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            sdk = root / 'Android SDK'
            ndk = sdk / 'ndk/27.0.12077973'
            ndk.mkdir(parents=True)
            properties = root / 'android/local.properties'
            properties.parent.mkdir()
            properties.write_text('sdk.dir=' + sdk.as_posix().replace(':', chr(92) + ':') + '\n')
            with patch.object(build, 'ROOT', root), patch.dict(os.environ, {}, clear=True):
                environment = build.android_environment({'PATH': 'initial'})
            self.assertEqual(Path(environment['ANDROID_HOME']), sdk)
            self.assertEqual(Path(environment['ANDROID_NDK_HOME']), ndk)

    def test_output_and_cache_must_be_independent(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            for output, cache in ((root, root), (root, root / 'cache'), (root / 'output', root)):
                with patch.dict(os.environ, {'OUTPUT_DIR': str(output), 'BUILD_DIR': str(cache)}):
                    with self.assertRaises(ValueError):
                        build.directories()


class DependencyTests(HostTests):
    def test_first_android_sdk_download_uses_host_archive(self):
        for host, archive_host in (('Linux', 'linux'), ('Darwin', 'mac'), ('Windows', 'win')):
            with self.subTest(host=host), tempfile.TemporaryDirectory() as folder:
                root = Path(folder)
                (root / 'android').mkdir()
                sdk = root / 'sdk'
                executable = 'sdkmanager.bat' if host == 'Windows' else 'sdkmanager'
                def download(url, file):
                    self.assertIn('commandlinetools-' + archive_host + '-', url)
                    with zipfile.ZipFile(file, 'w') as archive:
                        archive.writestr('cmdline-tools/bin/' + executable, 'tool')
                        archive.writestr('cmdline-tools/lib/tool.jar', 'library')
                with patch.object(deps, 'ROOT', root), patch.object(deps.platform, 'system', return_value=host), patch.object(deps.urllib.request, 'urlretrieve', side_effect=download), patch.object(deps, 'run') as run, patch.dict(os.environ, {'ANDROID_HOME': str(sdk)}, clear=True):
                    deps.android_sdk()
                self.assertTrue((sdk / 'cmdline-tools/latest/bin' / executable).is_file())
                self.assertEqual(run.call_count, 2)

    def test_installer_selects_targets_without_global_python_packages(self):
        for host in ('Linux', 'Darwin', 'Windows'):
            with self.subTest(host=host), tempfile.TemporaryDirectory() as folder:
                with patch.object(deps, 'ROOT', Path(folder)), patch.object(deps.platform, 'system', return_value=host), patch.object(deps.shutil, 'which', return_value='tool'), patch.object(deps.venv.EnvBuilder, 'create') as create, patch.object(deps, 'run') as run, patch.dict(os.environ, {}, clear=True):
                    deps.install('server')
                commands = [call.args[0] for call in run.call_args_list]
                self.assertTrue(any(all(target in command for target in deps.LINUX_TARGETS) for command in commands))
                pip = next(command for command in commands if 'pip' in command)
                self.assertIn('.tools', str(pip[0]))
                create.assert_called_once()

    def test_android_install_sets_targets_and_sdk(self):
        with patch.object(deps.shutil, 'which', return_value='tool'), patch.object(deps, 'run') as run, patch.object(deps, 'android_sdk') as sdk, patch.dict(os.environ, {}, clear=True):
            deps.install('android')
        self.assertTrue(any(all(target in call.args[0] for target in deps.ANDROID_TARGETS) for call in run.call_args_list))
        sdk.assert_called_once()

    def test_sdk_configuration_keeps_existing_properties(self):
        for existing in (False, True):
            with self.subTest(existing=existing), tempfile.TemporaryDirectory() as folder:
                root = Path(folder)
                sdk = root / 'sdk'
                manager = sdk / 'cmdline-tools/latest/bin/sdkmanager'
                manager.parent.mkdir(parents=True)
                manager.write_text('tool')
                properties = root / 'android/local.properties'
                properties.parent.mkdir()
                if existing:
                    properties.write_text('sdk.dir=custom\n')
                with patch.object(deps, 'ROOT', root), patch.object(deps.platform, 'system', return_value='Linux'), patch.object(deps, 'run') as run, patch.dict(os.environ, {'ANDROID_HOME': str(sdk)}, clear=True):
                    deps.android_sdk()
                expected = 'sdk.dir=' + sdk.resolve().as_posix().replace(':', chr(92) + ':') + '\n'
                self.assertEqual(properties.read_text(), 'sdk.dir=custom\n' if existing else expected)
                self.assertTrue(any('ndk;' + deps.NDK in call.args[0] for call in run.call_args_list))
