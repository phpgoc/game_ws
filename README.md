# game_ws

`ws` 是可开源的 WebSocket 游戏服务端目录。

[![Public WS CI](https://github.com/phpgoc/game_ws/actions/workflows/ci.yml/badge.svg)](https://github.com/phpgoc/game_ws/actions/workflows/ci.yml)

## License

本目录以 MIT License 发布；详见 [LICENSE](LICENSE)。

## 目录

- `share_type_public/`: 公共协议类型，用于 web / ws / Android。
- `rust/common/`: Rust WS 公共库，包含房间、连接、运行时。
- `rust/landlord/`: 斗地主 Rust 服务端。
- `rust/shenyang_mahjong/`: 沈阳麻将 Rust 服务端。
- `rust/holdem/`: Hold'em 系列 Rust 服务端，承载德州、明牌德州、短牌德州和奥马哈。
- `rust/tractor/`: 拖拉机 Rust 服务端。
- `rust/upgrade_common/`: 拖拉机与升级共享的牌、等级和分数进阶原语。
- `rust/upgrade/`: 升级 Rust 服务端。
- `rust/p2p/`: 独立的两人 WebRTC 信令服务与 STUN/TURN 临时凭证签发器，不依赖其他游戏 crate。
- `rust/server/`: 非官方多游戏统一 WebSocket 服务，按 JOIN 中的 `GameId` 路由到对应游戏；不包含 P2P。
- `rust/dominoes/`: 3–4 人双六西洋骨牌游戏 crate，由统一 `ws_server` 注册。
- `rust/niangniang/`: 四人娘娘升级游戏 crate，由统一 `ws_server` 注册。
- `rust/android_server/`: Android JNI bridge，按单游戏 feature 产出 `libws_server.so`。
- `android/`: Rust 服务共用的 Android 前台服务壳，每个 APK 只打包一个单游戏 `libws_server.so`。

## 支持平台与发布规则

维护脚本使用 Python 3.11+ 标准库，无需 pip、uv 或虚拟环境。
**下载运行发布二进制和安装 Android APK 不需要 Python**；Docker 原生命令的 Python 只在构建镜像中安装。
`ci/public.py` 与 `build_script/build.py` 完全独立于私有主项目。


各游戏 crate 仍可单独编译测试；部署时推荐使用统一入口和独立 P2P 服务：

- `ws_server`（斗地主、沈阳麻将、德州、拖拉机、升级、西洋骨牌、谁是地主、娘娘升级）
- `p2p`（独立的 P2P 信令与 TURN 服务）

平台规则如下：

| 目标平台 | 编译方式 | 公开 release |
| --- | --- | --- |
| Linux x86_64 musl | `python3 build_script/build.py server` | 是，发布 `ws_server` 和 `p2p` 两个静态可执行文件 |
| Windows x86_64 | 使用 `Dockerfile.windows` 交叉编译 GNU 版，或按本文 PowerShell 命令编译 MSVC 版 | 否 |
| Android APK | 使用 Gradle 或 `Dockerfile.android` 自行编译 | 否 |
| ARM64 Linux musl | 使用交叉工具链或 `Dockerfile.arm64` 自行编译 | 否 |

本文的 Docker 命令可在 Linux、Intel Mac 和 Apple Silicon Mac 上使用。统一指定
`linux/amd64` 是为了让 Android SDK 与交叉编译器使用一致的容器架构；Apple Silicon
会通过 Docker Desktop 的 amd64 模拟运行，因此首次构建会比 Intel/AMD 主机慢。

`python3 build_script/build.py server` 和 `python3 build_script/build.py docker` 只负责正式发布的
两个 Linux x86_64 musl server，不构建 APK、Windows 或 ARM Linux 产物。

独立检出开源仓库后，手动运行 Cargo 或 Gradle 命令前先准备不包含私有实现的依赖边界：

```sh
python3 ci/public.py prepare
```

Windows 用户可执行 `py -3 ci/public.py prepare`，不要求 Git Bash 或符号链接权限。
在完整 `lan_game` 仓库中构建时，脚本会直接使用已有的真实 sibling crate。

## 运行 Rust WS 服务

本地端口与协议 `GameId` 的对应关系固定如下。端口只用于本机/局域网部署，
客户端 JOIN 仍必须发送表中的 `GameId`；不要因为端口连续就推算游戏编号。

| GameId | 游戏/服务 | 统一服务 |
| ---: | --- | ---: |
| 1 | 斗地主 | `ws_server` |
| 2 | 沈阳麻将 | `ws_server` |
| 3、5、6、7 | 德州扑克合集 | `ws_server` |
| 4 | 拖拉机 | `ws_server` |
| 9 | P2P 信令 | 独立 `p2p` |
| 10 | 升级 | `ws_server` |
| 11 | 西洋骨牌 | `ws_server` |
| 12 | 谁是地主 | `ws_server` |
| 13 | 娘娘升级 | `ws_server` |

在公版仓库根目录运行：

```sh
cargo run -p ws_server -- --host 0.0.0.0 --port 9003
P2P_TURN_SECRET='replace-with-a-long-random-secret' \
P2P_TURN_PUBLIC_IP='203.0.113.10' \
cargo run --manifest-path rust/p2p/Cargo.toml -- --host 0.0.0.0 --port 9005
```

`p2p` 会在同一 Rust 进程内监听 UDP 3478 提供 STUN/TURN，并使用 UDP
49160-49200 作为 relay 端口；不依赖外部 coturn。局域网运行可以省略
`P2P_TURN_PUBLIC_IP` 自动选择本机地址，公网 NAT 部署必须配置公网 IP 和端口映射。
客户端会先使用 STUN 尝试直连；双方都报告直连失败后，服务才自动签发短期 TURN
凭证并切换到 relay，避免可直连时无谓占用中继流量。

参数：

- `--host 0.0.0.0`: 局域网可访问。
- `--host 127.0.0.1`: 只允许本机访问。
- `--port`: 指定端口。

命令行宿主若需先初始化数据库或模型，可在初始化前创建
`ws_common::RuntimeShutdownSignal`，用 `run_until_shutdown` 包裹启动 Future，
并将配套的 `runtime_stop_channel` 接收端传给
`run_game_registry_server_with_cli_until_stopped`。系统信号到达后会设置停止通道，
继续等待启动及已有任务排空；不会通过丢弃 Future 中止数据库写入。
普通命令行入口自动注册系统信号；嵌入式 `*_until_stopped` 接口仍只监听宿主提供的通道。

### 房间断线清理

房主断线或最后一名真人断线后，房间保留 30 秒重连宽限期。每个房间只保留当前有效的
清理任务；房主重连、后续断线替换清理令牌或房间被移除时，取消旧任务并释放其资源。
过期令牌不会清理重连后的房间，也不会影响同名重建的房间。宽限期从会话断线登记时
按单调时钟计时，后续通知入队、任务登记和调度延迟不会重新开始三十秒等待。房主断线
超时解散房间时，仍在线的玩家会收到解散事件。
房主尚未重连时，其他成员后续断线或反复重连再断线，虽会替换清理令牌，
仍沿用这次房主断线的原起点，不能续满三十秒。只有房主成功重连后再次断线
才开始新的宽限期；同名新房不继承旧房的起点。

连接处理循环返回错误或游戏回调 panic 时，也会移除会话登记、停止该连接的发送与心跳
任务，并按同样的 30 秒规则保留座位。单个连接的 panic 会被记录，监听服务继续接受
其他连接，原玩家可以在宽限期内重连。

通用路由已经提交入房、退出、解散或设置变更后，即使后续游戏扩展回调发生可展开的
panic，也会在持有房间服务锁时，先把已提交的通用通知交给其他成员的发送队列，再
执行失败连接的清理，避免断线通知越过入房通知。失败回调改写或追加的部分消息会被
丢弃，请求者不会收到成功响应。该机制不回滚游戏扩展已经修改的状态，也不保证异常
游戏状态可继续使用；`panic=abort`、进程强杀及客户端实际收到网络消息不在此保证内。

入房或重连的通用处理尚未返回时，游戏名单、头像或断线标记回调也可能已经部分修改
目标房间。此时即使新会话还没有绑定房间，也会在房间锁内移除受损目标房间、通知
已在线成员解散，再关闭失败连接；不发送部分入房消息，不清除中毒标记。原成员可
重新创建同名房间，旧对局已接受的创建、结算及结束任务仍由原任务所有者排空。

首次建房的游戏状态工厂或成员初始化失败时，也立即移除占位房间；后续同名建房必须
重新构造具体游戏状态，不能把占位公共状态当作已初始化房间接收新成员。新状态先由
房间接管再填充名单与头像，使部分初始化失败后仍可沿终止路径停止该状态；失败连接
不收到入房成功响应。初始化已经完成后的普通扩展回调失败仍遵循前述断线与通知规则。

具体游戏请求处理器发生可展开 panic 时，无论内部锁是否中毒，都在房间锁内终止并
移除该请求原先所属的房间，解绑成员并通知其余在线成员解散，再关闭失败连接；不返回
成功响应，不继续使用部分修改的对局。清理按房间实例核验身份，不移除已经重建的同名
房间；没有绑定房间的失败请求不影响其他房间。已接受的官方任务继续排空。

分派前读取暂停状态、START 刷新会员后的座位检查及会员标记更新，也包含在上述
游戏请求故障边界内；这些回调失败时不再调用具体游戏处理器，仍终止受损房间并
先向其他成员提交解散通知。普通暂停拒绝、会员不足或身份失效仍保留原有拒绝行为。

通用操作尚未返回时，暂停/恢复、离开/返回、AI 增删、换座或广播读取等游戏回调异常，
也按请求前的房间实例终止受损状态、解绑成员并通知其余在线成员解散。即使已经部分
改写名单、座位或设置，也不发送部分操作事件或成功响应；普通断线重连不能继续使用
该状态。已成功返回的通用操作与其后的扩展回调失败仍遵循前述已提交通知规则。

添加 AI 时，冲突检查每批只读取一次其他房间的名单。单个房间名单回调失败或中毒不应
使健康目标房间的 ADD_AI 失败；目标批次成功后，只移除异常房间并把其解散通知一并
提交。目标回调失败或 ID 空间不足时，不提前解绑其他房间，避免丢失解散通知。AI ID
会跳过在线会话、保留座位及本批已预留的 ID，空间耗尽则拒绝整批添加而不是无限重试。

通过运行时停止信号退出时，先关闭监听端口，取消未完成的 WebSocket 握手以及 JOIN /
START 鉴权等待，再等待已有连接移除会话、停止发送与心跳任务。随后通知所有房间的游戏
状态停止（包括没有官方对局句柄的自建服），取消尚在重连宽限期内的清理计时器，并排空
已经接受的官方创建、结束与结算任务后返回。统计句柄可以继续保留已停止的房间快照，
但不会因此让游戏循环或清理计时器继续运行；停服不等待 30 秒重连宽限期。
房间的 `request_stop` 回调发生可展开的 panic 时，会记录房间并继续停止其他房间、
取消清理计时器、通知官方结束任务并排空已接受的工作，最后返回包含失败房间的错误。
异常房间会尝试通过公共状态设置终止标记；中毒锁只用于写入终止标记，不清除 poison、
不恢复对局。公共状态回调本身也失败时仍继续其他清理，不保证该异常游戏循环已停止。
底层 `watch<bool>` 仅在值为 `true` 或停止控制端全部关闭时触发退出；`false` 更新
保持等待，不中断现有连接，也不关闭监听端口。

宿主取消运行时 Future（包括等待超时后丢弃或 abort 宿主任务）时，同样发出停止信号，
由独立任务继续完成连接清理和已经接受的官方创建、结束及结算任务；外部停止控制端仍存活
也不会阻止清理。正常等待运行时返回仍会等待排空完成；取消宿主时的清理在后台继续，
因此嵌入式宿主应优先使用停止通道并等待返回，且必须保持 Tokio 运行时存活以完成清理。

房间后台循环在登记及首次轮询时均核对游戏实例身份。任务已登记但尚未启动期间发生
清桌、换局、替换游戏状态或移除房间时，旧循环直接释放捕获资源，不读取旧状态，
也不把未执行的旧循环计为后台故障。已经开始执行的循环仍按原有状态校验退出；
其可展开 panic 继续计入停服结果，并且不能清理同名新房间。停服仍等待已接受的
当前实例循环完成，不因封闭任务登记而跳过这些任务。
异常循环的解散通知在释放房间服务锁前入队，保证同一连接重建房间时先收到旧房
解散，再收到新房入座响应。单个成员的发送队列已满或已关闭时仍继续通知其他
成员并完成原比赛结束任务；队列已满仅触发该慢连接的断开，不等待网络写入。
等待鉴权或房间／处理器锁时，除了优先响应取消信号，还会在等待结果就绪后
再次核对断线、停服及控制端关闭状态。取消若在工作 Future 返回的同一次轮询中
发生，丢弃其结果并释放已取得的锁，不继续提交请求；已提交状态的消息仍按原
顺序入队。此检查不代替各游戏提交时的实例与控制版本校验。

JOIN 与 START 的异步鉴权最多等待 10 秒；连接空闲时限更短时采用更短的时限。上游
未在时限内返回时，终止鉴权并关闭该连接，清理发送器、心跳任务和会话登记，不使用
默认授权放行请求。已入房玩家仍保留 30 秒重连宽限期。
JOIN 的昵称、房间号、头像地址和官方会话字段在调用授权接口前使用与实际入房
相同的长度校验；超限或昵称、房间号为空时返回 `ERROR_FORMAT`，不执行授权查询，
也不创建房间或改变当前座位。边界按 UTF-8 字节计数，分别为 64、128、1024 和
512 字节；头像和官方会话字段仍允许省略或为空。

单游戏和多游戏运行时的 `idle_timeout`、`heartbeat_interval` 必须大于零，且
不能超出本机单调时钟可表示的范围；
无效配置在绑定监听端口、设置运行上下文及发送 ready 之前返回错误，避免连接
建立后心跳任务 panic 或立即空闲超时。
心跳首次立即发送，后续按配置周期发送；运行时长暂停后只补一次当前心跳，
跳过已经错过的周期，避免集中补发挤满健康连接的发送队列。真正的队列积压
仍按原有慢连接规则断开；这不改变空闲超时，也不保证系统休眠后连接持续有效。
连接的读取、写入和心跳任务均持有退出通知守卫；正常结束、可展开 panic 或被
取消时都会通知连接主循环，首次轮询前取消也不遗漏。主循环取消尚未修改业务
状态的鉴权与锁等待，并统一停止其他传输任务、移除发送器及清理会话；普通断线
仍保留原有重连宽限期。此保障要求 Tokio 运行时继续工作，不包含进程 abort。
带 ready 通知的嵌入接口要求通道有可用容量（建议 `sync_channel(1)`）；通知使用
非阻塞入队，通道已满或接收端关闭时返回启动错误并释放监听端口，不阻塞异步运行
线程，也不在启动方无法接收 ready 时继续接入客户端。

鉴权及等待房间、处理器锁期间继续读取 WebSocket 控制帧；客户端发送 Close、连接
断开、发送队列溢出或服务停止时，取消尚未修改业务状态的等待，不再执行排队的应用请求。
取消等待处理器锁时也释放已经取得的房间锁。已修改状态的消息仍须在房间锁内按序入队，
随后完成会话清理，避免取消导致其他成员漏收已生效的变更。
应用请求按接收顺序处理，每连接最多排队 32 条；排队及正在处理的入站 payload
每连接最多 1 MiB，同一运行时的所有游戏连接共享 64 MiB 总预算。出队后仍持有预算，
直到处理结束、取消或连接清理时才归还。条数、字节预算或入站消息限流触发时断开连接。
预算只计原始 payload 字节，JSON 解析、WebSocket 内部缓冲等仍占用额外内存。
房间重连宽限期到期时，清理状态和解散通知入队在同一个房间锁内完成；
同一连接随后重新入房时，旧房间的 `DISBAND` 必须排在新 `JOINED` 之前。
这里只向有界队列入队，不等待客户端网络写入；单个满队列不会阻止其他成员收取解散通知。
到期清理会隔离读取成员名单、清零倒计时和停止游戏回调中的可展开 panic，并按房间服务
自己的会话登记解绑成员、发送解散通知及触发官方结束任务。停止回调失败时尝试写公共状态
终止标记，不清除中毒锁；若公共状态回调本身也失败，记录错误并继续清理，但不能保证
该异常游戏循环已停止。成员名单读取失败时，解散事件中的房主名称为空。
普通断线时，成员状态更新或清理令牌登记回调发生可展开 panic，会立即移除异常房间，
解绑其余会话并通知解散，丢弃未发送的部分断线事件，避免损坏房间无限占用名额或被重连复用。
该路径同样尝试停止游戏、触发官方结束任务且不清除中毒锁；正常断线仍保留原有重连宽限期。
主动解散及房主退出同样不依赖游戏成员名单来解绑会话，停止回调异常也会完成解散并返回
成功响应。普通成员退出时若移除成员、读取状态或停止回调异常，则整房终止并向其余在线
成员发送 `DISBAND`，退出者保留未入房的连接会话，可重新入房；不会发送部分构造的 `QUIT`。
斗地主、沈阳麻将、拖拉机、西洋骨牌、娘娘和谁是地主的状态索引清理先获取句柄快照，
释放全局索引锁后再读取单房间状态。单房间状态锁或公共状态锁中毒时只移除对应索引项，
不清除 poison、不恢复损坏对局；正常房间和其他房间的后续开局仍能继续。清理中的游戏
回调发生可展开 panic 时记录错误并继续处理其他房间，且按句柄身份保护同名新房间。
娘娘与谁是地主的动作、连续局和公共请求回调同样在释放索引锁后处理牌局，避免异常
毒化所有房间共享的索引。这里只保证异常隔离，不保证受损房间可重新游戏或其循环已停止；
房间终止和会话解绑仍由通用房间服务负责。

每个网络连接的发送队列最多缓存 256 条消息，积压 payload 总量最多 4 MiB
（含正在写入的一条消息），同一运行时的所有游戏连接另共享 64 MiB 出站 payload
总预算。任一上限耗尽时拒绝新消息并触发当前连接清理，其他连接不主动断开。所有
发送器副本共享预算，出队不会提前归还，发送完成、失败、超时或取消后才释放相应
预算。不同运行时各自记账，入站和出站预算独立；广播不会等待额度归还。
单条消息从等待可写到写入及 flush 的总时限为 10 秒。写入失败或超时会通知连接
清理，移除发送器、停止传输和心跳任务，并按原有重连宽限期处理房间成员。即使
队列尚未满，也不会无限等待慢连接完成一次写入。4 MiB 按原始 payload 长度计数，
不是进程内存上限，序列化及 WebSocket 内部缓冲仍会占用额外内存。供自建队列和
游戏单元测试使用的 `SessionSender::new`、`session_sender_channel` 保持原有消息接口，
只采用调用者设置的条数上限；网络运行时统一使用内部带字节预算的队列。

`JOIN` 的已验证用户身份只在入房成功后绑定到会话和座位；重复入房不能
切换当前座位绑定的用户。运行时仅在 `JOINED` 成功响应后应用该次会员结果，
失败请求保留原身份、会员标记和座位状态，也不会把临时身份带入之后的入房。
这部分是本地授权接口与状态机验证，不代表第三方登录或支付已经接入。

房间 `SETTING` 请求先校验整包参数，全部通过后再统一更新配置和参数默认值，
向房主回传完整配置并广播给其他成员。未知字段、越界数值或无效枚举索引会
返回 `ERROR_FORMAT`，不修改任何设置，也不广播；之后入房的玩家仍收到原配置。

## 检查和测试

```sh
cargo check --manifest-path rust/landlord/Cargo.toml
cargo test --manifest-path rust/landlord/Cargo.toml
cargo check --manifest-path rust/shenyang_mahjong/Cargo.toml
cargo check --manifest-path rust/holdem/Cargo.toml
cargo check --manifest-path rust/tractor/Cargo.toml
cargo check --manifest-path rust/upgrade_common/Cargo.toml
cargo check --manifest-path rust/upgrade/Cargo.toml
cargo check --manifest-path rust/p2p/Cargo.toml
cargo test --manifest-path rust/tractor/Cargo.toml
cargo test --manifest-path rust/upgrade_common/Cargo.toml
cargo test --manifest-path rust/upgrade/Cargo.toml
cargo test --manifest-path rust/p2p/Cargo.toml
```

公开仓库的 `Public WS CI` 在 push、pull request、手动触发和每周定时任务中免费运行：

- 对公开 Rust crate 和 Android bridge crate 执行 `rustfmt`、全部 target 测试和 `clippy -D warnings`；
- 对 `ws_server` 和 `p2p` 构建 Linux x86_64 musl 静态 release；
- 对 Android 支持的各单游戏包装构建同时包含 arm64-v8a 与 x86_64 的 APK，覆盖 JNI、NDK、Gradle 和 Kotlin 包装；
- 不启用依赖私有 `data` 的 `official` feature，不读取 secrets，不上传 artifact；Cargo 和 Gradle 依赖缓存按全部 `Cargo.toml` 的内容生成键。

独立检出开源仓库时，Cargo 和 rustfmt 仍需解析可选的私有 `data`、`runtime_common` 路径及仅供官方版使用的外部 AI 模块。
CI 仅把 `.github/fixtures` 中的空边界链接到预期位置，使未启用的依赖和条件模块能够完成解析；fixture
不包含私有实现，也不能用于构建 `official` feature。根仓库作为子模块使用时会继续解析真实的 `data`
crate、`runtime_common` 和 AI 模块。

`ws` 根目录不提交 `Cargo.lock`，构建、测试和元数据检查均根据当前 manifests 解析依赖，也不使用 `--locked`。需要在依赖已经缓存的环境中离线验证时，可使用 `--offline`；它只禁止联网，并不锁定依赖版本。嵌入主仓库时，Cargo 仍会按实际 workspace 和私有 sibling 依赖解析完整依赖图。

拖拉机和升级房间开始后都会锁定设置。拖拉机支持 2–3 副完整牌组，不提供删牌设置；升级支持 3–6 副，并可配置从低点数起删除牌面。两个游戏都不支持喝血、进贡或上贡，均按 `attacking_win_score`、`score_per_level` 和 `shutout_bonus_levels` 结算跳级。首局从 3（被删时取首个保留等级）开始，发牌中允许抢主/反主并决定首庄；后续局发牌时不亮主，庄家拿底后在同一个底牌操作窗口内先选主、再埋底。庄家方过庄后由庄家对家接庄，闲家上台后由原庄家下家接庄。首局默认总发牌 15 秒，后续局 3 秒；底牌操作窗口为出牌时间的 3 倍，选主不会重置倒计时。

西洋骨牌选先手、出牌、摸牌和过牌在当前操作窗口剩余秒数归零后拒绝人工请求，
不能趁后台超时动作尚未提交时继续操作。拒绝只回应请求者，不修改轮状态或广播；
剩余一秒时仍可操作，后台超时与无牌可出的强制摸牌、过牌继续沿用原规则。
三人及四人状态回归、真实 WebSocket 的消息隔离和后台推进回归同时覆盖此边界。

## 编译与发布 Rust WS 服务端

公版自建 WS 服务端不包含 official 统计、SQLite 或游戏 AI，也不接受添加/删除 AI
座位。斗地主、沈阳麻将和拖拉机需要真人凑齐人数；超时只执行保证牌局可继续的合法兜底动作。
AI 源码保存在私有仓库；`official` feature 接入服务端 AI，并额外启用会员校验与统计数据。
JOIN 响应通过 `supports_ai_players` 声明当前 WS 实例是否支持 AI，客户端不得根据连接地址或自身打包类型推断该能力。

推荐下载 Linux x86_64 musl release 产物。该产物是静态单文件，适合大多数 x86_64 Linux 服务器直接运行。

### Linux x86_64 musl（公开 release）

Ubuntu / Debian 安装依赖：

```sh
sudo apt update
sudo apt install -y build-essential musl-tools pkg-config
rustup toolchain install stable
rustup target add x86_64-unknown-linux-musl
```

在 `ws` 根目录构建两个发布文件：

```sh
python3 build_script/build.py server
```

产物位置：

```text
build_script/output/ws_server
build_script/output/p2p
```

不想在主机安装 Rust 和 musl 工具链时，可用 Docker 构建相同的两个文件：

```sh
python3 build_script/build.py docker
```

宿主只有 Docker 时也可直接执行：

```sh
mkdir -p build_script/output
docker build --platform linux/amd64 -t lan-game-ws-builder -f build_script/Dockerfile .
docker run --rm --platform linux/amd64 -v "$PWD/build_script/output:/workspace/build_script/output" lan-game-ws-builder
```


#### macOS 交叉编译 Linux musl

macOS 上交叉编译到 Linux musl 需要额外安装 linker。可以用 Homebrew 安装 [`FiloSottile/musl-cross`](https://github.com/FiloSottile/homebrew-musl-cross)：

```sh
brew install FiloSottile/musl-cross/musl-cross
rustup target add x86_64-unknown-linux-musl
```

确认 linker 已经在 PATH 中：

```sh
which x86_64-linux-musl-gcc
which x86_64-linux-musl-cc
```

临时指定 linker 构建：

```sh
CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=x86_64-linux-musl-gcc \
python3 build_script/build.py server
```

也可以写进本机 `~/.cargo/config.toml`，这样以后不用每次传环境变量：

```toml
[target.x86_64-unknown-linux-musl]
linker = "x86_64-linux-musl-gcc"
```

也可用 `python3 build_script/build.py deps-macos` 安装这套 x86_64 Linux 发布工具链。

### Android APK（用户自行编译）

每个 APK 只包含一个 server。`-Pgame` 可填写 `landlord`、
`shenyang_mahjong`、`holdem`、`tractor`、`dominoes`、`upgrade` 或 `p2p`。

本机安装 JDK 17、Android SDK 35、NDK 27 后，再安装 Rust Android 工具链：

```sh
cargo install cargo-ndk --version 4.1.2 --locked
rustup target add aarch64-linux-android x86_64-linux-android
```

构建可直接安装的 debug APK；默认同时包含 ARM64 真机与 x86_64 模拟器：

```sh
cd android
./gradlew --no-daemon :app:assembleDebug -Pgame=tractor
```

产物位于 `android/app/build/outputs/apk/debug/app-debug.apk`。Windows 主机把
`./gradlew` 换成 `.\gradlew.bat`。完整的环境变量、单 ABI、release APK 与签名说明见
[`android/README.md`](android/README.md)。

也可以完全用 Docker 编译。下面以拖拉机 APK 为例，替换 `GAME` 即可编译其余 6 个：

```sh
mkdir -p build_script/output/android
docker build \
  --platform linux/amd64 \
  --file build_script/Dockerfile.android \
  --build-arg GAME=tractor \
  --output type=local,dest=build_script/output/android \
  .
```

产物为 `build_script/output/android/tractor.apk`。该 Dockerfile 默认打包
`arm64-v8a,x86_64`；只要真机版本时增加 `--build-arg RUST_ABIS=arm64-v8a`。

### ARM64 Linux（用户自行编译）

推荐直接使用独立 Dockerfile 交叉编译两个 ARM64 musl Linux server：

```sh
mkdir -p build_script/output/arm64
docker build \
  --platform linux/amd64 \
  --file build_script/Dockerfile.arm64 \
  --output type=local,dest=build_script/output/arm64 \
  .
```

输出目录包含 `ws_server` 和 `p2p`。这些是 `aarch64-unknown-linux-musl` 静态可执行文件，
适用于 64 位 ARM Linux。每个服务只需分发一个文件，不依赖目标机器的 glibc 或其他外部 `.so`。

不用 Docker 时，需要先自行安装提供 `aarch64-linux-musl-gcc` 的 musl 交叉工具链，
然后安装 Rust target：

```sh
rustup target add aarch64-unknown-linux-musl
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=aarch64-linux-musl-gcc

cargo build --release \
  --target aarch64-unknown-linux-musl \
  --manifest-path Cargo.toml \
  -p ws_server \
  -p p2p \
  --no-default-features
```

本机构建产物位于 `target/aarch64-unknown-linux-musl/release/`。如果设备显示
`armv7l` 而不是 `aarch64`，则需改用 `armv7-unknown-linux-musleabihf` target 和
对应的 ARMv7 musl 交叉工具链；ARMv7 不使用 `Dockerfile.arm64`。

### Windows x86_64（兼容构建，不进入 release）

Windows 不是推荐运行环境。WS 服务端即使能运行，也要额外考虑 Windows 防火墙、局域网发现、杀毒软件、端口开放和执行策略等问题。Windows release 仅用于验证或自行构建；公开发布页优先提供 Linux musl 静态产物。

#### Docker 交叉编译 GNU 版

Linux Docker 可以使用 MinGW-w64 为 64 位 Windows 交叉编译两个 `.exe`。Dockerfile
使用 Rust 的 `x86_64-pc-windows-gnu` target；它不是 MSVC ABI，但产物可直接在 64 位
Windows 上运行：

```sh
mkdir -p build_script/output/windows-x86_64
docker build \
  --platform linux/amd64 \
  --file build_script/Dockerfile.windows \
  --output type=local,dest=build_script/output/windows-x86_64 \
  .
```

输出目录包含 `ws_server.exe` 和 `p2p.exe`。

#### Windows 原生编译 MSVC 版

需要 MSVC ABI 时，应在 Windows 原生环境编译。先安装 Rust stable，并在 Visual Studio
Installer 中安装“使用 C++ 的桌面开发”和 Windows SDK。然后在 `ws` 根目录的
PowerShell 中静态链接 MSVC CRT：

```powershell
rustup target add x86_64-pc-windows-msvc
$env:RUSTFLAGS = "-C target-feature=+crt-static"
try {
  cargo build --release `
    --target x86_64-pc-windows-msvc `
    --manifest-path Cargo.toml `
    -p ws_server `
    -p p2p `
    --no-default-features
} finally {
  Remove-Item Env:RUSTFLAGS -ErrorAction SilentlyContinue
}
```

产物位置：

```powershell
target\x86_64-pc-windows-msvc\release\ws_server.exe
target\x86_64-pc-windows-msvc\release\p2p.exe
```

例如运行统一非官方 server：

```powershell
.\target\x86_64-pc-windows-msvc\release\ws_server.exe --host 0.0.0.0 --port 9003
```

首次运行要允许 Windows 防火墙放行对应 TCP 端口。`p2p` 还需要放行 UDP 3478 和
UDP 49160-49200；公网部署还要配置路由器端口映射。

### 维护约束

维护 release 脚本、CI 或自动生成的构建说明时，保持以下约束：

```text
推荐 release 产物：Linux x86_64 musl 静态单文件。
release 包范围：`ws_server`、`p2p`。
`build.py server` 和 `build.py docker` 只生成上述两个 Linux x86_64 文件。
Android APK、ARM64 Linux musl 与 Windows GNU 可以使用独立 Dockerfile，但只能由用户按文档自行构建，不进入 release。
Windows 不作为推荐运行环境；Docker 交叉编译使用 x86_64-pc-windows-gnu，本机编译使用 x86_64-pc-windows-msvc + crt-static，并提醒防火墙、杀毒软件、端口开放和执行策略需要额外处理。
```

## 网络配置

服务使用纯 WS 协议。生产环境如果需要 WSS，可以用 Nginx 反向代理：

```nginx
upstream game_ws {
    server localhost:9003;
}

server {
    listen 443 ssl;
    server_name your.domain.com;

    ssl_certificate /path/to/cert.pem;
    ssl_certificate_key /path/to/cert.key;

    location / {
        proxy_pass http://game_ws;
        proxy_http_version 1.1;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";
    }
}
```
