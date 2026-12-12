use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, SocketAddr},
};

use stun::{
    attributes::ATTR_MESSAGE_INTEGRITY,
    error_code::CODE_ALLOC_QUOTA_REACHED,
    fingerprint::FINGERPRINT,
    integrity::MessageIntegrity,
    message::{
        CLASS_ERROR_RESPONSE, CLASS_REQUEST, Getter, METHOD_CHANNEL_BIND, METHOD_CREATE_PERMISSION,
        Message, MessageType, Method,
    },
    textattrs::{Nonce, Realm, Username},
};
use tokio::sync::Mutex;
use tokio::time::Instant;
use turn::{
    allocation::{allocation_manager::Manager, five_tuple::FiveTuple},
    auth::AuthHandler,
    proto::{PROTO_UDP, channum::ChannelNumber, peeraddr::PeerAddress},
};
use util::Conn;

use super::{nonces::NONCE_LIFETIME, transport::MAX_ACTIVE_RELAY_SOCKETS};

const MAX_PERMISSION_PEERS_PER_ALLOCATION: usize = 32;
const MAX_CHANNEL_NUMBERS_PER_ALLOCATION: usize = 32;
// Permission 与 ChannelBind 过期后允许有限次重建，避免持续刷新 allocation 时
// 反复创建 Tokio 定时任务；重复刷新仍然有效状态不会消耗重建额度。
const MAX_PERMISSION_TIMER_CREATIONS_PER_ALLOCATION: usize = 64;
const MAX_CHANNEL_TIMER_CREATIONS_PER_ALLOCATION: usize = 64;

#[derive(Default)]
pub(super) struct AllocationRequestLimits {
    allocations: HashMap<FiveTuple, AllocationLimits>,
}

struct AllocationLimits {
    username: String,
    relay_addr: SocketAddr,
    permission_peers: HashSet<IpAddr>,
    channel_numbers: HashSet<ChannelNumber>,
    permission_timer_creations: usize,
    channel_timer_creations: usize,
}

impl AllocationLimits {
    fn new(username: String, relay_addr: SocketAddr) -> Self {
        Self {
            username,
            relay_addr,
            permission_peers: HashSet::new(),
            channel_numbers: HashSet::new(),
            permission_timer_creations: 0,
            channel_timer_creations: 0,
        }
    }
}

struct Mutation {
    permission_peers: HashSet<IpAddr>,
    channel_binding: Option<ChannelBinding>,
}

struct ChannelBinding {
    number: ChannelNumber,
    peer: SocketAddr,
}

pub(super) struct QuotaRejection {
    transaction_id: stun::agent::TransactionId,
    method: Method,
    integrity_key: Vec<u8>,
}

impl AllocationRequestLimits {
    /// Limit each authenticated allocation before the TURN dependency creates timer tasks.
    pub(super) async fn check_and_record(
        &mut self,
        manager: &Manager,
        server_addr: SocketAddr,
        source: SocketAddr,
        packet: &[u8],
        realm: &str,
        auth: &(dyn AuthHandler + Send + Sync),
        nonces: &Mutex<HashMap<String, Instant>>,
    ) -> Option<QuotaRejection> {
        let (message, mutation) = mutation(packet)?;
        let tuple = FiveTuple {
            src_addr: source,
            dst_addr: server_addr,
            protocol: PROTO_UDP,
        };
        let info = manager
            .get_allocations_info(Some(vec![tuple]))
            .await
            .remove(&tuple)?;
        let (username, integrity_key) =
            authenticated_identity(&message, source, realm, auth, nonces).await?;
        if info.username != username {
            return None;
        }

        if !self.allocations.contains_key(&tuple)
            && self.allocations.len() >= MAX_ACTIVE_RELAY_SOCKETS
        {
            self.retain_live_allocations(manager).await;
        }
        if !self.allocations.contains_key(&tuple)
            && self.allocations.len() >= MAX_ACTIVE_RELAY_SOCKETS
        {
            return Some(QuotaRejection {
                transaction_id: message.transaction_id,
                method: message.typ.method,
                integrity_key,
            });
        }

        let allocation = manager.get_allocation(&tuple).await?;
        if mutation
            .permission_peers
            .iter()
            .any(|peer| peer.is_ipv4() != info.relay_addr.is_ipv4())
        {
            // The TURN implementation will return its usual peer-family error without
            // creating permission or channel state.
            return None;
        }

        let new_permission_timers = count_new_permissions(&allocation, &mutation).await;
        let new_channel_timer = match mutation.channel_binding.as_ref() {
            Some(binding) => {
                if let Some(existing_peer) = allocation.get_channel_addr(&binding.number).await {
                    if existing_peer != binding.peer {
                        return None;
                    }
                    0
                } else {
                    if allocation.get_channel_number(&binding.peer).await.is_some() {
                        return None;
                    }
                    1
                }
            }
            None => 0,
        };

        let same_allocation = self.allocations.get(&tuple).is_some_and(|limits| {
            limits.username == info.username && limits.relay_addr == info.relay_addr
        });
        if !same_allocation {
            self.allocations.remove(&tuple);
        }
        let limits = self
            .allocations
            .entry(tuple)
            .or_insert_with(|| AllocationLimits::new(info.username, info.relay_addr));
        if !limits.can_add(&mutation, new_permission_timers, new_channel_timer) {
            return Some(QuotaRejection {
                transaction_id: message.transaction_id,
                method: message.typ.method,
                integrity_key,
            });
        }
        limits.record(mutation, new_permission_timers, new_channel_timer);
        None
    }

    pub(super) async fn retain_live_allocations(&mut self, manager: &Manager) {
        let active = manager
            .get_allocations_info(None)
            .await
            .into_iter()
            .map(|(tuple, info)| (tuple, (info.username, info.relay_addr)))
            .collect::<HashMap<_, _>>();
        self.allocations.retain(|tuple, limits| {
            active.get(tuple).is_some_and(|(username, relay_addr)| {
                limits.username == *username && limits.relay_addr == *relay_addr
            })
        });
    }
}

impl AllocationLimits {
    fn can_add(
        &self,
        mutation: &Mutation,
        new_permission_timers: usize,
        new_channel_timer: usize,
    ) -> bool {
        let new_peers = mutation
            .permission_peers
            .iter()
            .filter(|peer| !self.permission_peers.contains(peer))
            .count();
        let new_channel = mutation
            .channel_binding
            .as_ref()
            .is_some_and(|binding| !self.channel_numbers.contains(&binding.number));
        self.permission_peers.len() + new_peers <= MAX_PERMISSION_PEERS_PER_ALLOCATION
            && (!new_channel || self.channel_numbers.len() < MAX_CHANNEL_NUMBERS_PER_ALLOCATION)
            && self.permission_timer_creations + new_permission_timers
                <= MAX_PERMISSION_TIMER_CREATIONS_PER_ALLOCATION
            && self.channel_timer_creations + new_channel_timer
                <= MAX_CHANNEL_TIMER_CREATIONS_PER_ALLOCATION
    }

    fn record(
        &mut self,
        mutation: Mutation,
        new_permission_timers: usize,
        new_channel_timer: usize,
    ) {
        self.permission_peers.extend(mutation.permission_peers);
        if let Some(binding) = mutation.channel_binding {
            self.channel_numbers.insert(binding.number);
        }
        self.permission_timer_creations += new_permission_timers;
        self.channel_timer_creations += new_channel_timer;
    }
}

impl QuotaRejection {
    pub(super) async fn send(
        &self,
        conn: &(dyn Conn + Send + Sync),
        destination: SocketAddr,
    ) -> std::result::Result<(), turn::Error> {
        let mut response = Message {
            transaction_id: self.transaction_id,
            ..Default::default()
        };
        response.build(&[
            Box::new(MessageType::new(self.method, CLASS_ERROR_RESPONSE)),
            Box::new(CODE_ALLOC_QUOTA_REACHED),
            Box::new(MessageIntegrity(self.integrity_key.clone())),
            Box::new(FINGERPRINT),
        ])?;
        conn.send_to(&response.raw, destination).await?;
        Ok(())
    }
}

async fn count_new_permissions(
    allocation: &turn::allocation::Allocation,
    mutation: &Mutation,
) -> usize {
    let mut count = 0;
    for peer in &mutation.permission_peers {
        if !allocation.has_permission(&SocketAddr::new(*peer, 0)).await {
            count += 1;
        }
    }
    count
}

fn mutation(packet: &[u8]) -> Option<(Message, Mutation)> {
    let mut message = Message {
        raw: packet.to_vec(),
        ..Default::default()
    };
    message.decode().ok()?;
    if message.typ.class != CLASS_REQUEST {
        return None;
    }

    match message.typ.method {
        METHOD_CREATE_PERMISSION => {
            // The TURN dependency reads the first XOR-PEER-ADDRESS for each loop
            // iteration. Count that same address once, matching the state it creates.
            let mut peer = PeerAddress::default();
            peer.get_from(&message).ok()?;
            Some((
                message,
                Mutation {
                    permission_peers: HashSet::from([peer.ip]),
                    channel_binding: None,
                },
            ))
        }
        METHOD_CHANNEL_BIND => {
            let mut number = ChannelNumber::default();
            number.get_from(&message).ok()?;
            if !number.valid() {
                return None;
            }
            let mut peer = PeerAddress::default();
            peer.get_from(&message).ok()?;
            Some((
                message,
                Mutation {
                    permission_peers: HashSet::from([peer.ip]),
                    channel_binding: Some(ChannelBinding {
                        number,
                        peer: SocketAddr::new(peer.ip, peer.port),
                    }),
                },
            ))
        }
        _ => None,
    }
}

async fn authenticated_identity(
    message: &Message,
    source: SocketAddr,
    configured_realm: &str,
    auth: &(dyn AuthHandler + Send + Sync),
    nonces: &Mutex<HashMap<String, Instant>>,
) -> Option<(String, Vec<u8>)> {
    // Match turn::server::request::Request::authenticate_request: that handler
    // accepts MESSAGE-INTEGRITY (SHA-1), checks the nonce, calls AuthHandler,
    // then verifies the same integrity attribute.
    if !message.contains(ATTR_MESSAGE_INTEGRITY) {
        return None;
    }
    let mut nonce = Nonce::new(stun::attributes::ATTR_NONCE, String::new());
    nonce.get_from(message).ok()?;
    let fresh_nonce = nonces
        .lock()
        .await
        .get(&nonce.text)
        .is_some_and(|created| created.elapsed() < NONCE_LIFETIME);
    if !fresh_nonce {
        return None;
    }

    let mut username = Username::new(stun::attributes::ATTR_USERNAME, String::new());
    let mut realm = Realm::new(stun::attributes::ATTR_REALM, String::new());
    username.get_from(message).ok()?;
    realm.get_from(message).ok()?;
    if realm.text != configured_realm {
        return None;
    }
    let key = auth.auth_handle(&username.text, &realm.text, source).ok()?;
    if MessageIntegrity(key.clone())
        .check(&mut message.clone())
        .is_err()
    {
        return None;
    }
    Some((username.text, key))
}

#[cfg(test)]
#[path = "request_limits/tests.rs"]
mod tests;
