#!/usr/bin/env bash
# Linux/macOS bootstrap；后续构建不需要手动激活 venv。
set -euo pipefail

usage() {
    echo 'Usage: bash build_script/install.sh <server|android|all>'
    echo 'server: Python 3.11+, Rust, Linux x86_64/ARM64 musl tools'
    echo 'android: Python 3.11+, Rust, JDK 17, Android SDK/NDK'
    echo 'all: both environments (Android SDK licenses require confirmation)'
}
if [[ $# -eq 0 ]]; then usage; exit 0; fi
if [[ $1 == --help || $1 == -h ]]; then usage; exit 0; fi
if [[ $# -ne 1 || ! $1 =~ ^(server|android|all)$ ]]; then usage >&2; exit 2; fi
profile=$1
script_dir=$(cd -- "$(dirname -- "$BASH_SOURCE")" && pwd)
system=$(uname -s)

if [[ $system == Linux ]]; then
    elevate=()
    if [[ $(id -u) -ne 0 ]]; then elevate=(sudo); fi
    if command -v apt-get >/dev/null; then
        packages=(python3 python3-venv build-essential pkg-config curl ca-certificates)
        if [[ $profile != server ]]; then packages+=(openjdk-17-jdk-headless); fi
        "${elevate[@]}" apt-get update
        "${elevate[@]}" apt-get install -y --no-install-recommends "${packages[@]}"
    elif command -v dnf >/dev/null; then
        packages=(python3 python3-pip gcc gcc-c++ make pkgconf-pkg-config curl ca-certificates)
        if [[ $profile != server ]]; then packages+=(java-17-openjdk-devel); fi
        "${elevate[@]}" dnf install -y "${packages[@]}"
    elif command -v pacman >/dev/null; then
        packages=(python python-pip base-devel pkgconf curl ca-certificates)
        if [[ $profile != server ]]; then packages+=(jdk17-openjdk); fi
        "${elevate[@]}" pacman -S --needed --noconfirm "${packages[@]}"
        if [[ $profile != server ]]; then export JAVA_HOME=/usr/lib/jvm/java-17-openjdk; fi
    else
        echo 'Install Python 3.11+ with venv, a C/C++ compiler, pkg-config and curl using your distribution package manager.' >&2
        exit 1
    fi
elif [[ $system == Darwin ]]; then
    if ! command -v brew >/dev/null; then
        echo 'Install Homebrew first: https://brew.sh' >&2; exit 1
    fi
    if ! xcode-select -p >/dev/null 2>&1; then
        xcode-select --install
        echo 'Complete Command Line Tools installation, then run this installer again.' >&2; exit 1
    fi
    brew install python@3.13 pkg-config
    export PATH="$(brew --prefix python@3.13)/libexec/bin:$PATH"
    if [[ $profile != server ]]; then
        brew install openjdk@17
        export JAVA_HOME="$(brew --prefix openjdk@17)/libexec/openjdk.jdk/Contents/Home"
        export PATH="$JAVA_HOME/bin:$PATH"
    fi
else
    echo 'Use build_script/install.ps1 on Windows.' >&2; exit 1
fi

python3 -c 'import sys; assert sys.version_info >= (3, 11), "Python 3.11+ required; upgrade your OS Python or use a newer Python installation."'
export PATH="$HOME/.cargo/bin:$PATH"
if ! command -v rustup >/dev/null; then
    temporary=$(mktemp -d)
    trap 'rm -rf -- "$temporary"' EXIT
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs -o "$temporary/rustup.sh"
    sh "$temporary/rustup.sh" -y --profile minimal --default-toolchain stable --no-modify-path
fi
python3 "$script_dir/build.py" deps "$profile"
echo 'Ready. Future Android builds may need JAVA_HOME pointing to the installed JDK 17.'
