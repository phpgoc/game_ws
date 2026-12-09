//! 自建服务启动时的本地地址选择；端口由运行时实际绑定。

use std::net::Ipv4Addr;

pub(crate) fn resolve_host(host: Option<String>) -> anyhow::Result<Ipv4Addr> {
    // 未指定地址时优先选择私网 IPv4，方便局域网联机；显式地址必须能解析
    // 成 IPv4，避免等到 bind 阶段才暴露配置错误。
    match host {
        Some(host) => host
            .parse::<Ipv4Addr>()
            .map_err(|_| anyhow::anyhow!("invalid host: {host}")),
        None => select_private_ipv4().ok_or_else(|| anyhow::anyhow!("no private ipv4 found")),
    }
}

fn select_private_ipv4() -> Option<Ipv4Addr> {
    let mut candidates = if_addrs::get_if_addrs().ok()?;
    candidates.sort_by(|a, b| a.name.cmp(&b.name));

    candidates.into_iter().find_map(|iface| match iface.ip() {
        std::net::IpAddr::V4(v4) if v4.is_private() => Some(v4),
        _ => None,
    })
}

#[cfg(test)]
#[path = "net/tests.rs"]
mod tests;
