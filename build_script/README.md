# WS 服务端构建

这里所有入口均构建用户自建的公开 WS/P2P 服务端。客户端构建使用主仓库的
script/build-client.py；官方后台使用 script/build-server.py，与这里的目标互不混用。

推荐部署 Linux 静态单文件。Windows、Android 支持自行构建，但不是推荐部署平台；
Python、Rust、JDK、SDK 等只在构建机需要，运行二进制或 APK 不需要 Python。

## 安装本机环境

在 ws 根目录运行，安装脚本没有业务默认值，省略参数仅显示帮助：

~~~sh
# Linux（Debian/Ubuntu、Fedora、Arch）或 macOS
bash build_script/install.sh server
bash build_script/install.sh android
bash build_script/install.sh all
~~~

~~~powershell
# Windows 原生 PowerShell
.\build_script\install.ps1 server
.\build_script\install.ps1 windows
.\build_script\install.ps1 android
.\build_script\install.ps1 all
~~~

server 安装 Python 3.11+、Rust stable、Linux x86_64/ARM64 目标和 Zig 交叉工具；
Windows 的 server 还安装 MSVC 目标。windows 仅安装 Windows 原生构建环境。
android 安装 Rust Android 双 ABI、JDK 17、cargo-ndk 4.1.2、SDK 35、Build Tools 35.0.0
及 NDK 27.0.12077973；all 安装当前宿主支持的全部环境。

macOS 需要先具备 Homebrew 和 Xcode Command Line Tools；脚本会检查并提示。
Windows 使用 winget 安装 Python、Rust、Visual Studio C++ Build Tools 和所需 JDK。
Linux 使用本机包管理器安装系统依赖；较旧发行版需要先升级到 Python 3.11+。
Android SDK 优先使用 ANDROID_HOME/ANDROID_SDK_ROOT，否则采用各系统标准用户目录；
缺少命令行工具时自动下载。SDK 许可由用户交互接受，不自动同意。

已有 Python/Rust/系统依赖时可直接运行：

~~~sh
python3 build_script/build.py deps server
python3 build_script/build.py deps android
python3 build_script/build.py deps all
~~~

Linux 交叉编译工具存放在 build_script/.tools/<宿主系统-架构>/，不会向系统 Python
安装 pip 包。构建时自动使用，不需要手动激活 venv；WSL 和 Windows 的工具环境相互隔离。
deps-macos 保留为 deps server 的 macOS 兼容入口。

## 构建目标

所有命令从 ws 根目录运行；Windows 把 python3 换成 py -3。
不传子命令只显示帮助。保留已有 server/docker 的 Linux x86_64 默认行为，避免破坏 release 调用。

| 命令 | 目标 | 默认输出，相对 build_script/output/ |
| --- | --- | --- |
| python3 build_script/build.py server | Linux x86_64 musl | official_server、ws_server、p2p |
| python3 build_script/build.py server linux-x86_64 | 同上 | official_server、ws_server、p2p |
| python3 build_script/build.py server linux-arm64 | Linux ARM64 musl | linux-arm64/ 下的三个服务 |
| py -3 build_script/build.py server windows | Windows x86_64 MSVC，限 Windows 宿主 | windows-x86_64/ 下的三个 .exe |
| python3 build_script/build.py server all | 两种 Linux 架构；Windows 宿主另含 Windows | 对应各目标目录 |
| python3 build_script/build.py android official_server | 官方游戏服务双 ABI debug APK | android/official_server.apk |
| python3 build_script/build.py android all | 三类服务各生成一个 APK | android/<游戏>.apk |

Linux 的 x86_64、ARM64 分别是 x86_64-unknown-linux-musl、aarch64-unknown-linux-musl，
不是 32 位 x86 或 ARMv7。Linux/macOS/Windows 都可用 Zig 构建两种 Linux 架构；
已配置 musl linker 时优先复用 linker。Linux native musl 和 Windows MSVC 使用静态 CRT。
Windows 目标只支持在 Windows 上编译，不提供 Windows 交叉编译入口，也不生成 macOS server。

Android 目标支持 official_server、ws_server、p2p，
每个 APK 只包含一个服务；默认同时打包 arm64-v8a 和 x86_64：

~~~sh
python3 build_script/build.py android official_server --abis arm64-v8a
python3 build_script/build.py android all --release
~~~

release 未配置签名时归档为 <游戏>-release-unsigned.apk，需要自行签名才能安装；
debug APK 使用本机 debug key，可直接测试。Gradle 输出逐个归档，避免被下一个游戏覆盖。

OUTPUT_DIR 可改输出根目录，BUILD_DIR 可改 Cargo 缓存目录；两个目录必须独立，不能指向源码根或其祖先。
缓存按平台隔离。原生 官方、非官方、P2P 三个服务全部成功后才替换该目标旧产物；Android 每完成一个游戏立即归档，
后续失败不删除已成功归档的 APK。所有构建均显式关闭默认 feature，不启用私有 official 或 AI。

## Docker

~~~sh
python3 build_script/build.py docker
python3 build_script/build.py docker linux-arm64
python3 build_script/build.py docker android --game tractor --abis arm64-v8a
python3 build_script/build.py docker android --game all
~~~

Docker 使用 Linux 容器，宿主只需 Python 3.11+ 和 Docker；也可直接调用对应 Dockerfile。
Windows server 始终使用 Windows 本机工具链，旧 Windows MinGW Docker 入口已移除。
官方 release 继续只发布 Linux x86_64 的 official_server、ws_server 和 p2p，其余目标的构建支持不改变发布范围。

Windows 首次运行需要允许防火墙放行所用 TCP 端口；P2P 的 TURN 还使用 UDP 3478 和
UDP 49160–49200。公网部署仍需配置对应路由器端口映射。
