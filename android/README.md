# Android WS Server Wrapper

这个目录是官方、非官方、P2P 三类服务共用的 Android 前台服务壳。
官方 APK 包含七款官方游戏且不含私有 AI，非官方 APK 包含四种扑克玩法，P2P APK
提供信令和内置 STUN/TURN。每个 APK 打包一类服务的 `libws_server.so`，通过同一套
JNI 接口控制启动、正常停服和连接/房间统计。

## 依赖

- JDK 17
- Android SDK Platform 35 / Build Tools 35.0.0
- Android NDK `27.0.12077973`
- `cargo-ndk`
- Rust targets `aarch64-linux-android`、`x86_64-linux-android`

在 Android Studio 的 SDK Manager 中安装 SDK、Build Tools 和 NDK 后，配置环境变量。
Linux / macOS 示例：

```sh
export ANDROID_HOME="$HOME/Android/Sdk"
export ANDROID_NDK_HOME="$ANDROID_HOME/ndk/27.0.12077973"
```

macOS 的 SDK 默认路径通常是 `$HOME/Library/Android/sdk`。Windows PowerShell 示例：

```powershell
$env:ANDROID_HOME = "$env:LOCALAPPDATA\Android\Sdk"
$env:ANDROID_NDK_HOME = "$env:ANDROID_HOME\ndk\27.0.12077973"
```

安装 Rust 目标和 `cargo-ndk`：

```sh
rustup toolchain install stable
rustup target add aarch64-linux-android x86_64-linux-android
cargo install cargo-ndk --version 4.1.2 --locked
```

如果这是独立检出的 `game_ws` 仓库，先在 `ws` 根目录运行：

```sh
python3 ci/public.py prepare
```

仅源码构建维护工具需要 Python 3.11+；生成的 APK 和 Rust 服务运行时均不依赖 Python。

Windows 用户可执行 `py -3 ci/public.py prepare`，无须 Git Bash。完整 `lan_game`
仓库已经有真实 sibling crate，不需要创建 fixture。

## 选择 server

用 `-Pgame` 选择 APK 中的服务；省略时为 `official_server`：

| `-Pgame` | 服务 | 默认端口 |
| --- | --- | --- |
| `official_server` | 七款官方游戏，无 AI | 9001 |
| `ws_server` | 非官方德州系列 | 9003 |
| `p2p` | P2P 信令与内置 STUN/TURN | 9005 |

## 在本机编译 APK

Linux / macOS：

```sh
cd android
./gradlew --no-daemon :app:assembleDebug -Pgame=official_server
```

Windows PowerShell：

```powershell
cd android
.\gradlew.bat --no-daemon :app:assembleDebug -Pgame=official_server
```

默认同时包含真机 `arm64-v8a` 和模拟器 `x86_64`。也可只构建一个 ABI：

```sh
./gradlew --no-daemon :app:assembleDebug \
  -Pgame=official_server \
  -PrustAbis=arm64-v8a
```

Gradle 会先用 `cargo-ndk` 构建所选 Rust 库。产物为：

```text
app/build/outputs/apk/debug/app-debug.apk
```

该文件已用本机 debug key 签名，可以直接安装测试。连续编译不同 server 时，Gradle 会
覆盖同一个 `app-debug.apk`，因此要在每次构建后改名保存。例如一次编译全部 3 类：

```sh
mkdir -p ../build_script/output/android
for game in official_server ws_server p2p; do
  ./gradlew --no-daemon :app:assembleDebug -Pgame="$game"
  cp app/build/outputs/apk/debug/app-debug.apk \
    "../build_script/output/android/${game}.apk"
done
```

需要 release APK 时运行：

```sh
./gradlew --no-daemon :app:assembleRelease -Pgame=official_server
```

未配置签名时，产物 `app/build/outputs/apk/release/app-release-unsigned.apk` 不能直接安装。
请使用自己的 keystore，通过 Android Studio 或 Android SDK 的 `apksigner` 签名；仓库不会
保存用户签名密钥。

## 使用 Docker 编译 APK

不在主机安装 JDK、Android SDK、NDK 和 Rust Android target 时，在 `ws` 根目录运行：

```sh
mkdir -p build_script/output/android
docker build \
  --file build_script/Dockerfile.android \
  --build-arg GAME=official_server \
  --output type=local,dest=build_script/output/android \
  .
```

产物为 `build_script/output/android/official_server.apk`。`GAME` 支持上表中的 3 个值。
默认同时构建两个 ABI；只打包 ARM64 真机版本：

```sh
docker build \
  --file build_script/Dockerfile.android \
  --build-arg GAME=official_server \
  --build-arg RUST_ABIS=arm64-v8a \
  --output type=local,dest=build_script/output/android \
  .
```

Docker 会缓存 JDK、SDK、NDK 和 Rust 工具链。编译全部 3 类 APK 时，依次替换 `GAME`
并重复命令即可，已有工具链层不会重复下载。

## 常见问题

- `cargo ndk` 找不到：确认 `cargo install cargo-ndk --version 4.1.2 --locked` 成功，并把 `$HOME/.cargo/bin` 加入 `PATH`。
- 找不到 SDK 或 NDK：检查 `ANDROID_HOME` 和 `ANDROID_NDK_HOME`，NDK 版本必须与实际目录一致。
- APK 无法安装：debug APK 可直接测试；release APK 必须先签名。
- 模拟器或真机报 ABI 不匹配：模拟器使用 `x86_64`，常见真机使用 `arm64-v8a`；不确定时保留默认双 ABI。
- Android 最低版本为 API 26，即 Android 8.0。

## 统一构建入口

从 ws 根目录可以自动安装本机工具链，逐个构建并归档 APK：

~~~sh
bash build_script/install.sh android
python3 build_script/build.py android official_server
python3 build_script/build.py android all
python3 build_script/build.py android official_server --abis arm64-v8a --release
~~~

Windows 使用 ./build_script/install.ps1 android 安装环境，构建命令里的 python3
换成 py -3。产物位于 build_script/output/android/，按服务类别命名；未签名 release APK
带 -release-unsigned 后缀。环境安装与各平台用法见[统一构建说明](../build_script/README.md)。

## 发布规则

Android APK 供用户自行构建，不进入官方 release。Linux x86_64 release 仍只发布
official_server、ws_server 与 p2p。统一入口另支持 Linux ARM64 和 Windows 原生 MSVC 服务端；
Windows 不提供跨宿主编译。
