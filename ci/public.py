#!/usr/bin/env python3
"""独立开源仓库的依赖边界和 CI 检查，仅使用 Python 标准库。"""
from __future__ import annotations

import argparse
from pathlib import Path
import re
import shutil
import sys

ROOT = Path(__file__).resolve().parents[1]
AI_GAMES = ('landlord', 'shenyang_mahjong', 'tractor', 'upgrade', 'dominoes')


def prepare(root=ROOT):
    root = Path(root).resolve()
    boundaries = [('data', ('Cargo.toml',)), ('runtime_common', ('Cargo.toml',)),
                  ('ai', (*tuple(f'{game}/src/embedded/mod.rs' for game in AI_GAMES),
                          'server/Cargo.toml', 'server/src/lib.rs'))]
    # 先校验已有路径，避免遇到损坏 sibling 前已创建其他边界。
    for name, required in boundaries:
        destination = root.parent / name
        if destination.exists() or destination.is_symlink():
            if any(not (destination / file).is_file() for file in required):
                raise ValueError(f'Existing sibling {name} is incomplete: {destination}')
    for name, required in boundaries:
        destination = root.parent / name
        if destination.exists():
            print(f'Using existing sibling {name}; official remains disabled.')
            continue
        fixture = root / '.github/fixtures' / name
        if any(not (fixture / file).is_file() for file in required):
            raise ValueError(f'Public fixture is incomplete: {fixture}')
        try:
            destination.symlink_to(fixture, target_is_directory=True)
        except OSError:
            # Windows 未启用开发者模式时，无需管理员权限即可准备独立源码构建。
            shutil.copytree(fixture, destination)
        print(f'Prepared empty public fixture: {destination}')


def check(root=ROOT):
    source = (Path(root) / '.github/workflows/ci.yml').read_text(encoding='utf-8')
    if re.search(r'--all-features|features:.*\bofficial\b|--features.*\bofficial\b', source):
        raise ValueError('Public WS CI must never enable the private official feature.')
    flattened = source.replace('\n', ' ')
    for command in ('test', 'clippy', 'build'):
        if not re.search(rf'cargo {command} .{{0,300}}--no-default-features', flattened):
            raise ValueError(f'Public CI lacks explicit feature boundary: cargo {command}')
    print('Public WS CI explicitly excludes official features.')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    if sys.version_info < (3, 11):
        parser.exit(2, 'Python 3.11+ is required only for maintenance commands.\n')
    parser.add_argument('command', nargs='?', choices=['prepare', 'check'])
    args = parser.parse_args()
    if not args.command:
        parser.print_help()
        return 0
    try:
        (prepare if args.command == 'prepare' else check)()
    except (OSError, ValueError) as error:
        parser.exit(1, f'error: {error}\n')
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
