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
SERVICES = ('ws_server', 'p2p')
TARGET = 'x86_64-unknown-linux-musl'


def run(command, *, environment=None):
    subprocess.run([str(item) for item in command], cwd=ROOT,
                   env=dict(os.environ, **environment) if environment is not None else None, check=True)


def public_prepare():
    spec = importlib.util.spec_from_file_location('ws_public_boundary', ROOT / 'ci/public.py')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    module.prepare(ROOT)


def server():
    public_prepare()
    output = Path(os.environ.get('OUTPUT_DIR') or ROOT / 'build_script/output').resolve()
    cache = Path(os.environ.get('BUILD_DIR') or ROOT / 'build_script/target').resolve()
    protected = [ROOT, *ROOT.parents]
    if output in protected or cache in protected or output == cache or output in cache.parents or cache in output.parents:
        raise ValueError('Output and build cache must be separate non-root directories.')
    output.mkdir(parents=True, exist_ok=True)
    environment = {'CARGO_TARGET_DIR': str(cache / 'linux')}
    if platform.system() == 'Darwin' and shutil.which('x86_64-linux-musl-gcc'):
        environment['CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER'] = os.environ.get('CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER') or 'x86_64-linux-musl-gcc'
    # Docker 的 output 是独立挂载；staging 必须位于其中才能同文件系统 rename。
    with tempfile.TemporaryDirectory(prefix='.ws-build-', dir=output) as temporary:
        stage = Path(temporary)
        for service in SERVICES:
            manifest = ROOT / ('rust/server/Cargo.toml' if service == 'ws_server' else 'rust/p2p/Cargo.toml')
            # 旧版 Debian musl-gcc 不支持 static PIE；只对最终二进制固定静态重定位。
            run(['cargo', 'rustc', '--release', '--target', TARGET, '--manifest-path', manifest,
                 '-p', service, '--bin', service, '--no-default-features',
                 '--', '-C', 'target-feature=+crt-static', '-C', 'relocation-model=static'], environment=environment)
            source = cache / 'linux' / TARGET / 'release' / service
            if not source.is_file() or source.stat().st_size == 0:
                raise ValueError(f'Missing or empty artifact: {source}')
            shutil.copy2(source, stage / service)
            (stage / service).chmod(0o755)
        output.mkdir(exist_ok=True)
        # 两个文件均构建成功才更新产物；不递归清空用户指定的输出目录。
        for service in SERVICES:
            (stage / service).replace(output / service)
    print(f'Built {len(SERVICES)} Linux x86_64 musl artifacts in {output}')


def docker():
    output = Path(os.environ.get('OUTPUT_DIR') or ROOT / 'build_script/output').resolve()
    if output in [ROOT, *ROOT.parents]:
        raise ValueError('Output must be a non-root directory outside source roots.')
    output.mkdir(parents=True, exist_ok=True)
    image = os.environ.get('WS_BUILDER_IMAGE') or 'lan-game-ws-builder'
    run(['docker', 'build', '--platform', 'linux/amd64', '--tag', image, '--file', ROOT / 'build_script/Dockerfile', ROOT])
    run(['docker', 'run', '--rm', '--platform', 'linux/amd64',
         '--volume', f'{output}:/workspace/build_script/output', image])
    print(f'Built {len(SERVICES)} Linux x86_64 musl artifacts in Docker: {output}')


def deps_macos():
    if platform.system() != 'Darwin':
        raise ValueError('deps-macos only supports macOS.')
    if not shutil.which('brew'):
        raise ValueError('Install Homebrew first, then retry deps-macos.')
    run(['brew', 'tap', 'FiloSottile/musl-cross'])
    run(['brew', 'install', 'musl-cross'])
    rustup = shutil.which('rustup')
    if not rustup:
        run(['brew', 'install', 'rustup'])
        prefix = subprocess.run(['brew', '--prefix', 'rustup'], check=True, capture_output=True, text=True).stdout.strip()
        rustup = str(Path(prefix) / 'bin/rustup')
        run([rustup, 'toolchain', 'install', 'stable'])
        run([rustup, 'default', 'stable'])
        print(f'Add {Path(prefix) / "bin"} to PATH before building.')
    run([rustup, 'target', 'add', TARGET])
    print('Ready. Run: python3 build_script/build.py server')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    if sys.version_info < (3, 11):
        parser.exit(2, 'Python 3.11+ is required only for maintenance commands.\n')
    parser.add_argument('command', nargs='?', choices=['server', 'docker', 'deps-macos'])
    args = parser.parse_args()
    if not args.command:
        parser.print_help()
        return 0
    try:
        {'server': server, 'docker': docker, 'deps-macos': deps_macos}[args.command]()
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f'error: {error}\n')
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
