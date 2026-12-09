#!/usr/bin/env python3
"""公开服务构建工具；运行发布二进制和 APK 无需 Python。"""
from __future__ import annotations

import argparse
import importlib.util
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
SERVICES = ('official_server', 'ws_server', 'p2p')
SERVICE_MANIFESTS = {
    'official_server': 'rust/official_server/Cargo.toml',
    'ws_server': 'rust/server/Cargo.toml',
    'p2p': 'rust/p2p/Cargo.toml',
}
SERVICE_PACKAGES = {'official_server': 'ws_official_server', 'ws_server': 'ws_server', 'p2p': 'p2p'}
TARGET = 'x86_64-unknown-linux-musl'
TARGETS = {'linux-x86_64': TARGET, 'linux-arm64': 'aarch64-unknown-linux-musl',
           'windows': 'x86_64-pc-windows-msvc'}
GAMES = SERVICES
ABIS = ('arm64-v8a', 'x86_64')


def run(command, *, environment=None, cwd=None):
    print('+ ' + subprocess.list2cmdline([str(item) for item in command]), flush=True)
    subprocess.run([str(item) for item in command], cwd=cwd or ROOT,
                   env=dict(os.environ, **environment) if environment is not None else None, check=True)


def public_prepare():
    spec = importlib.util.spec_from_file_location('ws_public_boundary', ROOT / 'ci/public.py')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    module.prepare(ROOT)


def directories():
    output = Path(os.environ.get('OUTPUT_DIR') or ROOT / 'build_script/output').resolve()
    cache = Path(os.environ.get('BUILD_DIR') or ROOT / 'build_script/target').resolve()
    protected = [ROOT, *ROOT.parents]
    if output in protected or cache in protected or output == cache or output in cache.parents or cache in output.parents:
        raise ValueError('Output and build cache must be separate non-root directories.')
    return output, cache


def tools_environment():
    host = platform.system().lower() + '-' + platform.machine().lower()
    binary = ROOT / 'build_script/.tools' / host / ('Scripts' if platform.system() == 'Windows' else 'bin')
    environment = {'PATH': os.pathsep.join((str(binary), str(Path.home() / '.cargo/bin'), os.environ.get('PATH', '')))}
    environment['RUSTUP_TOOLCHAIN'] = 'stable'
    python = binary / ('python.exe' if platform.system() == 'Windows' else 'python')
    if python.is_file():
        environment['CARGO_ZIGBUILD_PYTHON_PATH'] = str(python)
    return environment


def server(target='linux-x86_64'):
    if target == 'all':
        targets = ('linux-x86_64', 'linux-arm64') + (('windows',) if platform.system() == 'Windows' else ())
        for item in targets:
            server(item)
        return
    if target == 'windows' and platform.system() != 'Windows':
        raise ValueError('Windows server requires a Windows host with MSVC; cross-compilation is not provided.')
    output, cache = directories()
    if target != 'linux-x86_64':
        output /= 'windows-x86_64' if target == 'windows' else target
    triple = TARGETS[target]
    environment = tools_environment()
    environment['CARGO_TARGET_DIR'] = str(cache / ('windows' if target == 'windows' else 'linux'))
    linker_key = 'CARGO_TARGET_' + triple.upper().replace('-', '_') + '_LINKER'
    linker = os.environ.get(linker_key)
    if target != 'windows' and not linker:
        arch = 'x86_64' if target == 'linux-x86_64' else 'aarch64'
        linker = shutil.which(arch + '-linux-musl-gcc', path=environment['PATH'])
        native_arch = platform.machine().lower() in (('x86_64', 'amd64') if arch == 'x86_64' else ('aarch64', 'arm64'))
        if not linker and platform.system() == 'Linux' and native_arch:
            linker = shutil.which('musl-gcc', path=environment['PATH'])
    if linker:
        environment[linker_key] = linker
        cc_key = 'CC_' + triple.replace('-', '_')
        environment[cc_key] = os.environ.get(cc_key, linker)
    native = target == 'windows' or bool(linker)
    if not native and not shutil.which('cargo-zigbuild', path=environment['PATH']):
        raise ValueError('Linux cross builds need cargo-zigbuild and Zig. Run install.sh server or install.ps1 server first.')
    public_prepare()
    output.mkdir(parents=True, exist_ok=True)
    # Docker 的 output 是独立挂载；staging 必须位于其中才能同文件系统 rename。
    with tempfile.TemporaryDirectory(prefix='.ws-build-', dir=output) as temporary:
        stage = Path(temporary)
        for service in SERVICES:
            manifest = ROOT / SERVICE_MANIFESTS[service]
            # 旧版 Debian musl-gcc 不支持 static PIE；只对最终二进制固定静态重定位。
            command = ['cargo', 'rustc' if native else 'zigbuild', '--release', '--target', triple,
                       '--manifest-path', manifest, '-p', SERVICE_PACKAGES[service], '--bin', service, '--no-default-features']
            if native:
                command += ['--', '-C', 'target-feature=+crt-static']
                if target != 'windows':
                    command += ['-C', 'relocation-model=static']
            run(command, environment=environment)
            name = service + ('.exe' if target == 'windows' else '')
            source = Path(environment['CARGO_TARGET_DIR']) / triple / 'release' / name
            if not source.is_file() or source.stat().st_size == 0:
                raise ValueError(f'Missing or empty artifact: {source}')
            shutil.copy2(source, stage / name)
            (stage / name).chmod(0o755)
        output.mkdir(exist_ok=True)
        # 三个文件均构建成功才更新产物；不递归清空用户指定的输出目录。
        for artifact in stage.iterdir():
            artifact.replace(output / artifact.name)
    print(f'Built {len(SERVICES)} {target} server artifacts in {output}')


def docker(target='linux-x86_64', game='all', abis=ABIS):
    output, _ = directories()
    if target != 'linux-x86_64':
        output /= 'android' if target == 'android' else target
    output.mkdir(parents=True, exist_ok=True)
    if target != 'linux-x86_64':
        games = (GAMES if game == 'all' else (game,)) if target == 'android' else (None,)
        for item in games:
            dockerfile = 'Dockerfile.android' if item else 'Dockerfile.arm64'
            with tempfile.TemporaryDirectory(prefix='.ws-build-', dir=output) as temporary:
                command = ['docker', 'build', '--platform', 'linux/amd64', '--file', ROOT / 'build_script' / dockerfile,
                           '--output', f'type=local,dest={temporary}']
                if item:
                    command += ['--build-arg', f'GAME={item}', '--build-arg', 'RUST_ABIS=' + ','.join(abis)]
                run([*command, ROOT])
                names = (f'{item}.apk',) if item else SERVICES
                for name in names:
                    artifact = Path(temporary) / name
                    if not artifact.is_file() or not artifact.stat().st_size:
                        raise ValueError(f'Missing or empty Docker artifact: {artifact}')
                for name in names:
                    (Path(temporary) / name).replace(output / name)
        print(f'Built {target} in Docker: {output}')
        return
    image = os.environ.get('WS_BUILDER_IMAGE') or 'lan-game-ws-builder'
    run(['docker', 'build', '--platform', 'linux/amd64', '--tag', image, '--file', ROOT / 'build_script/Dockerfile', ROOT])
    run(['docker', 'run', '--rm', '--platform', 'linux/amd64',
         '--volume', f'{output}:/workspace/build_script/output', image])
    print(f'Built {len(SERVICES)} Linux x86_64 musl artifacts in Docker: {output}')


def deps(profile='server'):
    spec = importlib.util.spec_from_file_location('ws_build_deps', ROOT / 'build_script/deps.py')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    module.install(profile)


def parse_abis(value):
    result = tuple(value.split(','))
    if not result or any(abi not in ABIS for abi in result) or len(set(result)) != len(result):
        raise argparse.ArgumentTypeError('ABIs must be arm64-v8a, x86_64, or arm64-v8a,x86_64.')
    return result


def android_environment(environment):
    system = platform.system()
    sdk = os.environ.get('ANDROID_HOME') or os.environ.get('ANDROID_SDK_ROOT')
    properties = ROOT / 'android/local.properties'
    if not sdk and properties.is_file():
        for line in properties.read_text(encoding='utf-8').splitlines():
            if line.strip().startswith('sdk.dir='):
                sdk = line.strip().split('=', 1)[1].replace(chr(92) + ':', ':').replace(chr(92) * 2, chr(92))
                break
    if not sdk:
        if system == 'Windows':
            sdk = str(Path(os.environ.get('LOCALAPPDATA', Path.home() / 'AppData/Local')) / 'Android/Sdk')
        else:
            sdk = str(Path.home() / ('Library/Android/sdk' if system == 'Darwin' else 'Android/Sdk'))
    if Path(sdk).is_dir():
        environment['ANDROID_HOME'] = sdk
        ndk = os.environ.get('ANDROID_NDK_HOME') or str(Path(sdk) / 'ndk/27.0.12077973')
        if Path(ndk).is_dir():
            environment['ANDROID_NDK_HOME'] = ndk
    java = os.environ.get('JAVA_HOME')
    if not java:
        if system == 'Darwin':
            candidates = [Path('/opt/homebrew/opt/openjdk@17/libexec/openjdk.jdk/Contents/Home'),
                          Path('/usr/local/opt/openjdk@17/libexec/openjdk.jdk/Contents/Home')]
        elif system == 'Windows':
            candidates = sorted((Path(os.environ.get('ProgramFiles', 'C:/Program Files')) / 'Eclipse Adoptium').glob('jdk-17*'), reverse=True)
        else:
            candidates = sorted(Path('/usr/lib/jvm').glob('java-17*'))
        java = next((str(path) for path in candidates if (path / 'bin').is_dir()), None)
    if java:
        environment['JAVA_HOME'] = java
        environment['PATH'] = str(Path(java) / 'bin') + os.pathsep + environment['PATH']
    return environment


def android(game, abis=ABIS, release=False):
    output, cache = directories()
    output /= 'android'
    environment = android_environment(tools_environment())
    environment['CARGO_TARGET_DIR'] = str(cache / 'android')
    cargo = shutil.which('cargo', path=environment['PATH'])
    if not cargo:
        raise ValueError('cargo is required; run the local environment installer first.')
    public_prepare()
    output.mkdir(parents=True, exist_ok=True)
    mode = 'release' if release else 'debug'
    wrapper = ROOT / 'android' / ('gradlew.bat' if platform.system() == 'Windows' else 'gradlew')
    for item in GAMES if game == 'all' else (game,):
        source = ROOT / f'android/app/build/outputs/apk/{mode}'
        if source.is_dir():
            for old in source.glob('*.apk'):
                old.unlink()
        run([wrapper, '--no-daemon', '--console=plain', ':app:assembleRelease' if release else ':app:assembleDebug',
             f'-Pgame={item}', '-PrustAbis=' + ','.join(abis), f'-Pcargo={cargo}'],
            environment=environment, cwd=ROOT / 'android')
        artifacts = list(source.glob('*.apk'))
        if len(artifacts) != 1 or not artifacts[0].stat().st_size:
            raise ValueError(f'Expected one non-empty {item} APK in {source}')
        suffix = '-release-unsigned' if 'unsigned' in artifacts[0].stem else ('-release' if release else '')
        with tempfile.TemporaryDirectory(prefix='.ws-build-', dir=output) as temporary:
            staged = Path(temporary) / f'{item}{suffix}.apk'
            shutil.copy2(artifacts[0], staged)
            staged.replace(output / staged.name)
        print(f'Built Android {item}: {output / staged.name}')


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    if sys.version_info < (3, 11):
        parser.exit(2, 'Python 3.11+ is required only for maintenance commands.\n')
    commands = parser.add_subparsers(dest='command')
    native = commands.add_parser('server', help='构建 WS/P2P 服务端；默认保留 Linux x86_64 release 入口')
    native.add_argument('target', nargs='?', default='linux-x86_64', choices=(*TARGETS, 'all'))
    apk = commands.add_parser('android', help='构建单游戏 APK；all 将七种 APK 分别归档')
    apk.add_argument('game', choices=(*GAMES, 'all'))
    apk.add_argument('--abis', type=parse_abis, default=ABIS)
    apk.add_argument('--release', action='store_true', help='未签名 release APK 需要自行签名')
    container = commands.add_parser('docker', help='使用 Linux Docker 构建 Linux 或 Android 服务端')
    container.add_argument('target', nargs='?', default='linux-x86_64', choices=('linux-x86_64', 'linux-arm64', 'android'))
    container.add_argument('--game', choices=(*GAMES, 'all'), default='all')
    container.add_argument('--abis', type=parse_abis, default=ABIS)
    setup = commands.add_parser('deps', help='安装 Rust 目标及构建工具；系统依赖使用 install.sh 或 install.ps1')
    setup.add_argument('profile', nargs='?', default='server', choices=('server', 'windows', 'android', 'all'))
    commands.add_parser('deps-macos', help='兼容旧入口，安装 macOS 上的 Linux 服务端构建工具')
    args = parser.parse_args(argv)
    try:
        if args.command == 'server':
            server(args.target)
        elif args.command == 'android':
            android(args.game, args.abis, args.release)
        elif args.command == 'docker':
            if args.target != 'android' and (args.game != 'all' or args.abis != ABIS):
                parser.error('--game and --abis are only valid for Docker Android builds.')
            docker(args.target, args.game, args.abis)
        elif args.command == 'deps':
            deps(args.profile)
        elif args.command == 'deps-macos':
            if platform.system() != 'Darwin':
                raise ValueError('deps-macos only supports macOS.')
            deps('server')
        else:
            parser.print_help()
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f'error: {error}\n')
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
