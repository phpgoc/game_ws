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
- `rust/official_server/`: 七款官方游戏的统一服务；默认无 AI，单个 `official` feature 接入主项目的私有 AI、会员与统计。
- `rust/server/`: 非官方德州系列统一 WebSocket 服务，按 JOIN 中的 `GameId` 路由到对应玩法。
- `rust/dominoes/`: 3–4 人双六西洋骨牌游戏 crate，由统一 `official_server` 注册。
- `rust/niangniang/`: 四人或六人娘娘升级游戏 crate，由统一 `official_server` 注册。
- `rust/android_server/`: Android JNI bridge，按官方、非官方或 P2P feature 产出 `libws_server.so`。
- `android/`: Rust 服务共用的 Android 前台服务壳，每个 APK 只打包一类服务的 `libws_server.so`。

## 支持平台与发布规则

维护脚本使用 Python 3.11+ 标准库；跨平台 Linux 编译工具由安装入口放入隔离的本地 Python 环境。
**下载运行发布二进制和安装 Android APK 不需要 Python**；Docker 原生命令的 Python 只在构建镜像中安装。
`ci/public.py` 与 `build_script/build.py` 完全独立于私有主项目。


各游戏 crate 只提供规则与 handler，可单独编译测试；三类可执行服务都可从本子项目构建：

- `official_server`（斗地主、沈阳麻将、拖拉机、升级、西洋骨牌、谁是地主、娘娘升级；默认无 AI）
- `ws_server`（非官方德州、明牌德州、短牌德州、奥马哈）
- `p2p`（独立的 P2P 信令与 TURN 服务）

平台规则如下：

| 目标平台 | 编译方式 | 公开 release |
| --- | --- | --- |
| Linux x86_64 musl | `python3 build_script/build.py server` | 是，发布 `official_server`、`ws_server` 和 `p2p` 三个静态可执行文件 |
| Windows x86_64 | 在 Windows 运行 `py -3 build_script/build.py server windows`，使用 MSVC | 否 |
| Android APK | 运行 `python3 build_script/build.py android all` 或使用 Gradle/Docker | 否 |
| ARM64 Linux musl | 运行 `python3 build_script/build.py server linux-arm64` 或使用 Docker | 否 |

本文的 Docker 命令可在 Linux、Intel Mac 和 Apple Silicon Mac 上使用。统一指定
`linux/amd64` 是为了让 Android SDK 与交叉编译器使用一致的容器架构；Apple Silicon
会通过 Docker Desktop 的 amd64 模拟运行，因此首次构建会比 Intel/AMD 主机慢。

`python3 build_script/build.py server` 和 `python3 build_script/build.py docker` 只负责正式发布的
三个 Linux x86_64 musl server；显式指定目标可另构建 ARM64、Windows 和 Android 服务端，见
[统一构建说明](build_script/README.md)。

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
| 1 | 斗地主 | `official_server` |
| 2 | 沈阳麻将 | `official_server` |
| 3、5、6、7 | 德州扑克合集 | `ws_server` |
| 4 | 拖拉机 | `official_server` |
| 9 | P2P 信令 | 独立 `p2p` |
| 10 | 升级 | `official_server` |
| 11 | 西洋骨牌 | `official_server` |
| 12 | 谁是地主 | `official_server` |
| 13 | 娘娘升级 | `official_server` |

在公版仓库根目录运行：

```sh
cargo run -p ws_official_server --bin official_server -- --host 0.0.0.0 --port 9001
cargo run -p ws_server -- --host 0.0.0.0 --port 9003
P2P_TURN_SECRET='replace-with-a-long-random-secret' \
P2P_TURN_PUBLIC_IP='203.0.113.10' \
cargo run --manifest-path rust/p2p/Cargo.toml -- --host 0.0.0.0 --port 9005
```

完整主项目中启用 AI 的官方构建使用相同的 `ws_official_server` crate：

```sh
cargo run -p ws_official_server --features official --bin official_server -- --host 0.0.0.0 --port 9001
```

`official` 只引入可选的 `ai/server` 私有依赖；公开构建不包含该模块。主项目的
`official/server` 是兼容已有命令和私有集成测试的薄入口，转调同一个 crate。

`p2p` 会在同一 Rust 进程内监听 UDP 3478 提供 STUN/TURN，并使用 UDP
49160-49200 作为 relay 端口；不依赖外部 coturn。局域网运行可以省略
`P2P_TURN_PUBLIC_IP` 自动选择本机地址，公网 NAT 部署必须配置公网 IP 和端口映射。
客户端会先使用 STUN 尝试直连；双方都报告直连失败后，服务才自动签发短期 TURN
凭证并切换到 relay，避免可直连时无谓占用中继流量。

P2P 在处理请求及取得房间锁后复查连接和停止信号。权限查询在停服的同一次调度中
返回成功时，不再提交 JOIN；锁等待期间停服或停止控制端关闭时，也不转发排队信令、
更新直连结果或刷新 ICE 凭据。已经提交的通知仍按顺序入队，单个接收者队列溢出
不阻止另一位玩家接收该次通知；最终退房沿统一清理出口完成。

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
连接监督层和监听循环回收任务时，也隔离错误对象及 panic 载荷析构中的可展开异常；
递归异常不会中断监听或跳过停服时已接受任务的排空。监督日志只记录连接标识、
来源地址和失败类别，不格式化错误对象或异常载荷；全局 panic hook 的行为不变。
启动阶段的处理器上下文初始化失败时，先释放处理器锁，再隔离异常载荷析构；
随后释放监听端口、停止已初始化及部分初始化的房间并排空已接受任务，最后返回
初始化错误，不发送就绪通知。递归析构异常不会跳过这条启动失败清理路径。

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
房间的 `request_stop` 回调发生可展开的 panic 时，会累计失败数量并继续停止其他房间、
取消清理计时器、通知官方结束任务并排空已接受的工作，最后返回包含失败房间数量的错误。
停止、清零倒计时及公共停止标记后备回调的 panic 载荷析构也单独隔离；析构再次发生
可展开 panic 时，不再析构二次载荷，避免递归异常中断其他房间停止或跳过成员解绑。
普通异常载荷正常释放；这一保护不改变全局 panic hook 或 `panic=abort` 的行为。
官方后台任务回收同样隔离错误对象和 panic 载荷的析构，单个失败不能跳过其他已接受任务。
登记新任务时，先累计已完成任务的失败，再在任务登记锁外释放错误对象；清理期间开始
停服的，会重新核对准入并拒绝尚未登记的任务，失败计数仍在最终排空时报告。
公共停服诊断和返回错误只记录失败类型或数量，不附带房间号，也不再拼接逐房列表。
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
监督层捕获循环 panic 后，先完成当前房间的终止、成员解绑和解散通知入队，
释放房间锁后才丢弃异常载荷；载荷析构再次 panic 也不能跳过已完成的清理。
监督层诊断不复制房间号或异常正文，只报告错误类别和是否仍属于当前实例；
Rust 全局 panic hook 的输出行为保持不变。
七款官方游戏用 `GameLoopRegistration` 保护尚未开始任务的状态索引；任务被拒绝、
跳过或丢弃时，只删除仍指向旧实例的条目，不读取旧牌局锁，也不删除同名新实例。
清理中毒索引时保留中毒标记，状态析构在释放索引锁后执行。任务开始后交回游戏
原有清理逻辑，终局私牌和结算快照的保留规则不变。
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
空闲超时需要能留出正值的半周期。实际心跳周期取请求值和空闲超时一半中的较小者；
命令行入口默认使用 20 秒心跳，并同样预留半个空闲周期的余量。正常回复 Pong 的
客户端可以保活，停止回应的连接仍按空闲超时断开。
心跳首次立即发送，后续按有效周期发送；运行时长暂停后只补一次当前心跳，
跳过已经错过的周期，避免集中补发挤满健康连接的发送队列。真正的队列积压
仍按原有慢连接规则断开；这不改变空闲超时，也不保证系统休眠后连接持续有效。
连接的读取、写入和心跳任务均持有退出通知守卫；正常结束、可展开 panic 或被
取消时都会通知连接主循环，首次轮询前取消也不遗漏。主循环取消尚未修改业务
状态的鉴权与锁等待，并统一停止其他传输任务、移除发送器及清理会话；普通断线
仍保留原有重连宽限期。此保障要求 Tokio 运行时继续工作，不包含进程 abort。
带 ready 通知的嵌入接口要求通道有可用容量（建议 `sync_channel(1)`）；通知使用
非阻塞入队，通道已满或接收端关闭时返回启动错误并释放监听端口，不阻塞异步运行
线程，也不在启动方无法接收 ready 时继续接入客户端。

P2P 运行时也在连接上限耗尽时于 WebSocket 握手前关闭新连接，拒绝计数每秒最多
汇总一次，停服时输出尚未报告的尾数；没有拒绝则不输出。官方服务与 P2P/API 共用
两级服务端日志，默认 `error`，临时 `RUST_LOG=warn` 只增加警告；不会输出房间号、
昵称或会话凭据。
P2P 和官方服务每月日志最多 4 MiB、保留三个月，单条记录最多 16 KiB；达到上限后
清空当月旧记录并保留容量标记，单个服务日志占用上限约 12 MiB。
真实连接回归验证超额拒绝全部计数、原连接继续处理请求、断开后新连接可补位。

统一运行时在总连接名额耗尽时直接关闭新接入的 TCP 连接。连接上限拒绝的日志
每秒最多汇总一次，退出时报告尚未输出的计数；汇总包含服务名、准入阶段、
上限和拒绝数，便于排查超载并控制高频拒绝产生的日志量。

统一 WebSocket 运行时最多保留 4,096 个接入连接，并将并发 WebSocket 握手限制为 256 个；
超出任一上限的新 TCP 连接会在完成 WebSocket 升级前关闭。握手成功后立即归还握手名额，
因此该限制只约束握手期间的资源占用，不减少可保持在线的连接上限。
握手上限拒绝使用独立的汇总计数，按秒记录并在退出时报告尚未输出的数量。

鉴权及等待房间、处理器锁期间继续读取 WebSocket 控制帧；客户端发送 Close、连接
断开、发送队列溢出或服务停止时，取消尚未修改业务状态的等待，不再执行排队的应用请求。
JOIN 准入和 START 会员刷新在同一运行时共用 64 个授权查询名额，所有注册游戏共享；
取得名额后才构造实际查询，排队时不持有游戏处理器或房间锁。排队、等待处理器锁和
实际查询共用最多 10 秒的授权期限（空闲超时更短时取其值）；超时或取消会归还名额。
每次继续轮询授权任务前和取得结果后均复查同一截止时间；名额、处理器锁或肯定结果
恰好在到期时变为就绪，也不能继续发起查询或提交过期授权。
取消等待处理器锁时也释放已经取得的房间锁。已修改状态的消息仍须在房间锁内按序入队，
随后完成会话清理，避免取消导致其他成员漏收已生效的变更。
应用请求按接收顺序处理，每连接最多排队 32 条；排队及正在处理的入站 payload
每连接最多 1 MiB，同一运行时的所有游戏连接共享 64 MiB 总预算。出队后仍持有预算，
直到处理结束、取消或连接清理时才归还。条数、字节预算或入站消息限流触发时断开连接。
预算只计原始 payload 字节，JSON 解析、WebSocket 内部缓冲等仍占用额外内存。
请求关联只单独保存非空、至多 64 字节的 ASCII `request_id`，不复制整份 `data`；
JOIN 授权预检查及 JOIN、聊天、设置、AI 座位和换座等公共路由直接借用已解析的
JSON，只复制业务类型使用的字段，避免为未知扩展字段另复制一份 payload。
请求号只回显到发起连接、同一路由的响应，游戏事件和其他玩家的消息不携带该请求号。
无法解析的应用帧仍被忽略，后续合法请求可以继续处理。安全日志只记录连接标识、
来源地址、错误类别，以及 JSON 错误的行列位置；不输出可能含客户端原始值的解析
错误正文，避免错误字段中的凭据或长字符串进入日志。每条连接最多记录四条坏帧诊断；
后续坏帧只累计计数，并在连接退出时输出一条汇总，避免高频错误淹没日志。二进制
应用帧同样只记录类别。传输层断连日志按 WebSocket 错误枚举输出类别，不输出
UTF-8 错误携带的客户端片段、关闭原因或其他底层错误正文。
房间重连宽限期到期时，清理状态和解散通知入队在同一个房间锁内完成；
同一连接随后重新入房时，旧房间的 `DISBAND` 必须排在新 `JOINED` 之前。
这里只向有界队列入队，不等待客户端网络写入；单个满队列不会阻止其他成员收取解散通知。
到期清理会隔离读取成员名单、清零倒计时和停止游戏回调中的可展开 panic，并按房间服务
自己的会话登记解绑成员、发送解散通知及触发官方结束任务。停止回调失败时尝试写公共状态
终止标记，不清除中毒锁；若公共状态回调本身也失败，记录错误并继续清理，但不能保证
该异常游戏循环已停止。成员名单读取失败时，解散事件中的房主名称为空。
断线、退房、到期名单读取和跨房间 AI 名单扫描同样隔离已捕获异常的载荷析构，
二次异常不会跳过解绑、解散通知或让健康房间的 AI 批次失败；目标房间的 AI 名单
异常仍交给请求故障边界整房终止，不把受损状态当作成功结果继续使用。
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
（含正在编码和写入的消息），同一运行时的所有游戏连接另共享 64 MiB 出站 payload
总预算。任一上限耗尽时拒绝新消息并触发当前连接清理，其他连接不主动断开。所有
发送器副本共享预算，出队不会提前归还，发送完成、失败、超时或取消后才释放相应
预算。不同运行时各自记账，入站和出站预算独立；广播不会等待额度归还。
单条消息从等待可写到写入及 flush 的总时限为 10 秒。写入失败或超时会通知连接
清理，移除发送器、停止传输和心跳任务，并按原有重连宽限期处理房间成员。即使
队列尚未满，也不会无限等待慢连接完成一次写入。4 MiB 按编码后的 payload 字节计数，
不是进程内存上限，原始业务值、容器容量及 WebSocket 内部缓冲仍会占用额外内存。供自建队列和
游戏单元测试使用的 `SessionSender::new`、`session_sender_channel` 保持原有消息接口，
只采用调用者设置的条数上限；网络运行时统一使用内部带字节预算的队列。

通用请求及八款游戏的后台事件通过 `deliver_dispatch` 统一发送。JSON 每写入一段
编码字节前先预留连接及运行时预算，UTF-8 与转义都按实际编码长度计数；不再先
生成整批字符串再检查额度。队列满或关闭时在编码前拒绝；编码失败、超限及接收端
关闭会归还部分编码占用的额度和队列位置。单个接收者触发背压后跳过该批余下
消息，仍按顺序发送给其他接收者。编码期间不持有全服发送器映射锁。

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
- 对 `official_server`、`ws_server` 和 `p2p` 构建 Linux x86_64 musl 静态 release；
- 对 Android 支持的官方、非官方及 P2P 三类包装构建同时包含 arm64-v8a 与 x86_64 的 APK，覆盖 JNI、NDK、Gradle 和 Kotlin 包装；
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

推荐部署 Linux musl 静态单文件；Windows 和 Android 支持自行构建，但不是推荐部署平台。
完整的环境安装、宿主/目标矩阵、输出位置和 Docker 用法见
[构建说明](build_script/README.md)。

在 ws 根目录运行：

~~~sh
# Linux/macOS：安装 Python、Rust 和 Linux x86_64/ARM64 构建环境
bash build_script/install.sh server
python3 build_script/build.py server linux-x86_64
python3 build_script/build.py server linux-arm64

# 安装 Android 环境；一次构建全部三类服务 APK
bash build_script/install.sh android
python3 build_script/build.py android all
~~~

Windows 原生 PowerShell：

~~~powershell
./build_script/install.ps1 windows
py -3 build_script/build.py server windows
~~~

server all 构建两种 Linux 架构，Windows 宿主另构建 Windows MSVC 版。
Windows server 只在 Windows 上编译，不要求跨宿主构建。macOS 作为构建宿主，
不产生 macOS server。Android 环境与 APK 支持 Linux、macOS、Windows 三种宿主。

Linux x86_64 的既有 server/docker 无目标参数入口继续可用，公开 release 仍只发布
official_server、ws_server、p2p 三个 Linux x86_64 musl 文件。ARM64、Windows、Android 的脚本支持
不改变公开 release 范围。每个 Android APK 只包含一个服务，详细说明见
[Android 文档](android/README.md)。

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
