"""本机构建工具安装；由 build.py deps 或系统 bootstrap 调用。"""
from __future__ import annotations

import os
from pathlib import Path
import platform
import shutil
import subprocess
import tempfile
import urllib.request
import venv
import zipfile

ROOT = Path(__file__).resolve().parents[1]
LINUX_TARGETS = ('x86_64-unknown-linux-musl', 'aarch64-unknown-linux-musl')
ANDROID_TARGETS = ('aarch64-linux-android', 'x86_64-linux-android')
NDK = '27.0.12077973'
COMMAND_LINE_TOOLS = '11076708'


def run(command):
    print('+ ' + subprocess.list2cmdline([str(item) for item in command]), flush=True)
    subprocess.run([str(item) for item in command], cwd=ROOT, check=True)


def android_sdk():
    system = platform.system()
    if system == 'Windows':
        default = Path(os.environ.get('LOCALAPPDATA', Path.home() / 'AppData/Local')) / 'Android/Sdk'
    else:
        default = Path.home() / ('Library/Android/sdk' if system == 'Darwin' else 'Android/Sdk')
    sdk = Path(os.environ.get('ANDROID_HOME') or os.environ.get('ANDROID_SDK_ROOT') or default).expanduser().resolve()
    manager = sdk / 'cmdline-tools/latest/bin' / ('sdkmanager.bat' if system == 'Windows' else 'sdkmanager')
    if not manager.is_file():
        host = {'Linux': 'linux', 'Darwin': 'mac', 'Windows': 'win'}[system]
        url = f'https://dl.google.com/android/repository/commandlinetools-{host}-{COMMAND_LINE_TOOLS}_latest.zip'
        with tempfile.TemporaryDirectory(prefix='ws-android-tools-') as temporary:
            archive = Path(temporary) / 'tools.zip'
            print(f'Downloading Android command-line tools: {url}', flush=True)
            urllib.request.urlretrieve(url, archive)
            with zipfile.ZipFile(archive) as source:
                source.extractall(temporary)
            destination = manager.parents[1]
            destination.parent.mkdir(parents=True, exist_ok=True)
            if destination.exists():
                raise ValueError(f'Incomplete Android command-line tools at {destination}; repair or move it first.')
            shutil.copytree(Path(temporary) / 'cmdline-tools', destination)
            if system != 'Windows':
                for executable in (destination / 'bin').iterdir():
                    executable.chmod(0o755)
    run([manager, '--sdk_root=' + str(sdk), '--licenses'])
    run([manager, '--sdk_root=' + str(sdk), 'platform-tools', 'platforms;android-35',
         'build-tools;35.0.0', 'ndk;' + NDK])
    properties = ROOT / 'android/local.properties'
    if not properties.exists():
        properties.write_text('sdk.dir=' + sdk.as_posix().replace(':', r'\:') + '\n', encoding='utf-8')
    print(f'ANDROID_HOME={sdk}')
    print(f'ANDROID_NDK_HOME={sdk / "ndk" / NDK}')


def install(profile):
    system = platform.system()
    if system not in ('Linux', 'Darwin', 'Windows'):
        raise ValueError('Local builds support Linux, macOS and Windows hosts.')
    if profile == 'windows' and system != 'Windows':
        raise ValueError('Windows server builds require a Windows host.')
    cargo_bin = Path.home() / '.cargo/bin'
    os.environ['PATH'] = str(cargo_bin) + os.pathsep + os.environ.get('PATH', '')
    os.environ['RUSTUP_TOOLCHAIN'] = 'stable'
    if not shutil.which('rustup'):
        raise ValueError('Install Python/Rust/system tools with build_script/install.sh or install.ps1 first.')
    run(['rustup', 'toolchain', 'install', 'stable', '--profile', 'minimal'])
    if profile in ('server', 'all'):
        run(['rustup', 'target', 'add', *LINUX_TARGETS])
        tools = ROOT / 'build_script/.tools' / (system.lower() + '-' + platform.machine().lower())
        python = tools / ('Scripts/python.exe' if system == 'Windows' else 'bin/python')
        venv.EnvBuilder(with_pip=True).create(tools)
        run([python, '-m', 'pip', 'install', '--disable-pip-version-check',
             'cargo-zigbuild==0.23.4', 'ziglang==0.14.1'])
    if profile == 'windows' or (profile in ('server', 'all') and system == 'Windows'):
        run(['rustup', 'target', 'add', 'x86_64-pc-windows-msvc'])
    if profile in ('android', 'all'):
        if not shutil.which('java'):
            raise ValueError('JDK 17 is required; run the system installer with the android profile first.')
        run(['rustup', 'target', 'add', *ANDROID_TARGETS])
        run(['cargo', 'install', 'cargo-ndk', '--version', '4.1.2', '--locked'])
        android_sdk()
    print(f'Build environment ready: {profile} ({system}). Server runtimes do not require Python.')
