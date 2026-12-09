# 公共 WebSocket 运行时

官方游戏、非官方游戏共用本库；P2P 使用独立信令运行时，并复用通用停止和 Android 包装能力。
服务由 `GameRegistry` 中的处理器决定支持的游戏，JOIN 必须携带 `GameId`。

- `runtime/handler.rs`：处理器接口、游戏编号声明、AI 能力和准入回调。
- `runtime/registry.rs`：建立游戏编号与处理器、房间服务的映射；注册冲突先校验后写入。
- `runtime/connection.rs`：WebSocket 握手、请求队列、限流、JOIN 绑定和连接任务清理。
- `runtime/delivery.rs`：通用请求与游戏后台事件共用的发送入口，按接收者隔离背压。
- `runtime/message_queue/serialization.rs`：JSON 编码前预留字节预算，额度随消息保留到写入完成。
- `runtime/server.rs`：统一监听入口、连接监督和正常停服。
- `room/join.rs`：入房、座位恢复和成员快照。
- `room/requests.rs`：公共路由、设置、退出、解散等请求。
- `room/ai_control.rs`：AI 座位、离开和返回请求；能力由当前处理器声明。
- `room/background/registration.rs`：清理尚未开始就被丢弃的游戏循环索引，按实例身份保护同名新局。

单个处理器可声明多个 `game_ids()`，如四种扑克玩法；这些编号共享处理器与房间服务，
不同游戏处理器拥有独立房间集合。注册表不枚举全部公共协议编号，新增游戏只需在对应
官方或非官方入口登记处理器。

`run_room_runtime*` 仍用于嵌入式宿主与单游戏集成测试；部署入口使用注册表运行时。
Android 的官方、非官方包装也调用同一注册表运行时，P2P 包装调用独立信令运行时。

公开 `official_server` 与主项目启用 `official` feature 的构建共用
`ws_official_server` crate；其可选私有依赖为主项目 `ai/server`。本库不依赖具体游戏或私有 AI。
