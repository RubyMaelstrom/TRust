//! HTML §9.4.4 port endpoints outlive their realm-specific wrappers. A transfer moves
//! ownership of the queue, not its messages, and the receiving queue starts disabled.
//! Local WHATWG HTML snapshot e5071a20 (2026-09-06), #transferMessagePort.

use super::{Ctx, HostState, TrustJsHostTask, TrustJsWorkerInbox, Value, host_arg_string};
use std::collections::{HashMap, VecDeque};
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicU64, Ordering},
};

const MAX_PORTS: usize = 16_384;
const MAX_QUEUED_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Default)]
pub(super) enum Wake {
    #[default]
    None,
    Page(tokio::sync::mpsc::WeakUnboundedSender<TrustJsHostTask>),
    Worker(Weak<TrustJsWorkerInbox>),
    /// An AudioWorkletGlobalScope: wake its context's rendering thread.
    Callback(Arc<dyn Fn() + Send + Sync>),
}

impl Wake {
    pub(super) fn notify(&self) {
        match self {
            Self::None => {}
            Self::Page(sender) => {
                if let Some(sender) = sender.upgrade() {
                    let _ = sender.send(TrustJsHostTask::PortReady);
                }
            }
            Self::Worker(sender) => {
                if let Some(sender) = sender.upgrade() {
                    sender.wake_ports();
                }
            }
            Self::Callback(wake) => wake(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Owner {
    agent: u64,
    realm: u64,
}

/// HTML #structuredserializeinternal. A queued graph owns its shared
/// blocks independently of the sender's wrappers. No JS values or public
/// identifiers cross threads. Canceling a delivery drops the same owners.
#[derive(Clone, Default)]
pub(super) struct SharedBlocks(Option<Arc<SharedRecord>>);

struct SharedRecord {
    cluster: u64,
    buffers: Vec<trust_js::embed::SharedBuffer>,
    bytes: usize,
}

impl SharedBlocks {
    pub(super) fn read<'s>(ctx: &mut Ctx<'s>, list: Option<&Value<'s>>) -> Result<Self, Value<'s>> {
        let Some(list) = list.filter(|list| matches!(list.kind(), super::ValueKind::Obj(_))) else {
            return Ok(Self::default());
        };
        // A private, dense prelude List. No script runs and no lock is
        // held while collecting the owning references from the wrappers.
        let len = ctx
            .member_get(list, "length")?
            .as_num_opt()
            .unwrap_or_default() as usize;
        if len == 0 {
            return Ok(Self::default());
        }
        let cluster = ctx
            .host::<HostState>()
            .expect("shared message host")
            .cluster_id(ctx.host_job_context());
        let mut buffers = Vec::new();
        let mut bytes = 0usize;
        for i in 0..len {
            let item = ctx.member_get(list, &i.to_string())?;
            let buffer = ctx
                .shared_buffer(&item)
                .ok_or_else(|| ctx.make_error("TypeError", "Expected a shared data block"))?;
            bytes = bytes
                .saturating_add(buffer.max_byte_length())
                .saturating_add(std::mem::size_of_val(&buffer));
            buffers.push(buffer);
        }
        Ok(Self(Some(Arc::new(SharedRecord {
            cluster,
            buffers,
            bytes,
        }))))
    }

    fn bytes(&self) -> usize {
        self.0.as_ref().map_or(0, |record| record.bytes)
    }

    /// #structureddeserialize: a different agent cluster must never
    /// receive a wrapper. A missing attachment causes messageerror in JS.
    pub(super) fn receive<'s>(&self, ctx: &mut Ctx<'s>) -> Value<'s> {
        let Some(record) = self.0.as_ref() else {
            return Value::Undefined;
        };
        if ctx
            .host::<HostState>()
            .is_none_or(|s| s.cluster_id(ctx.host_job_context()) != record.cluster)
        {
            return Value::Null;
        }
        let values = record
            .buffers
            .iter()
            .map(|b| ctx.make_shared_buffer(b))
            .collect();
        ctx.make_array(values)
    }
}

#[derive(Clone)]
struct Packet {
    wire: String,
    shared: SharedBlocks,
}

impl Packet {
    fn len(&self) -> usize {
        self.wire.len().saturating_add(self.shared.bytes())
    }
}

struct Endpoint {
    owner: Option<Owner>,
    transfer_key: Option<String>,
    wake: Wake,
    peer: Option<u64>,
    enabled: bool,
    messages: VecDeque<(u64, Packet)>,
    /// HTML #broadcasting-to-other-browsing-contexts: a BroadcastChannel's
    /// storage key and channel name. Such an endpoint has no peer, is always
    /// enabled and receives every other same-key channel's messages.
    broadcast: Option<String>,
}

#[derive(Default)]
pub(super) struct Registry {
    ports: HashMap<u64, Endpoint>,
    next_id: u64,
    sequence: u64,
    queued_bytes: usize,
}

pub(super) struct Agent {
    pub registry: Arc<Mutex<Registry>>,
    pub wake: Wake,
    id: u64,
}

impl Default for Agent {
    fn default() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            registry: Arc::default(),
            wake: Wake::None,
            id: NEXT.fetch_add(1, Ordering::Relaxed),
        }
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.release(None);
    }
}

impl Agent {
    /// The storage key and name of every open BroadcastChannel, for tests.
    #[cfg(test)]
    pub fn broadcast_channels(&self) -> Vec<String> {
        let registry = self.registry.lock().unwrap();
        let mut channels: Vec<_> = registry
            .ports
            .values()
            .filter_map(|port| port.broadcast.clone())
            .collect();
        channels.sort();
        channels
    }

    pub fn release(&self, realm: Option<u64>) {
        let mut registry = self.registry.lock().unwrap();
        let ids: Vec<_> = registry
            .ports
            .iter()
            .filter_map(|(&id, port)| {
                port.owner
                    .filter(|owner| {
                        owner.agent == self.id && realm.is_none_or(|realm| owner.realm == realm)
                    })
                    .map(|_| id)
            })
            .collect();
        for id in ids {
            if let Some(port) = registry.ports.remove(&id) {
                registry.queued_bytes -= port
                    .messages
                    .iter()
                    .map(|(_, message)| message.len())
                    .sum::<usize>();
                if let Some(peer) = port.peer.and_then(|peer| registry.ports.get_mut(&peer)) {
                    peer.peer = None;
                }
            }
        }
    }

    pub fn scan_retained_memory(
        &self,
        visitor: &mut dyn trust_js::embed::HostRetainedMemoryVisitor,
    ) {
        let registry = self.registry.lock().unwrap();
        let bytes = registry.ports.capacity() * std::mem::size_of::<(u64, Endpoint)>()
            + registry
                .ports
                .values()
                .map(|port| {
                    port.messages.capacity() * std::mem::size_of::<(u64, Packet)>()
                        + port
                            .messages
                            .iter()
                            .map(|(_, message)| message.wire.capacity() + message.shared.bytes())
                            .sum::<usize>()
                })
                .sum::<usize>();
        visitor.allocation(trust_js::embed::RetainedManagedAllocation::new(
            "trust.message-port-queues",
            Arc::as_ptr(&self.registry) as usize,
            bytes,
        ));
    }
}

impl Registry {
    /// Discard in-flight transferred endpoints by capability key, returning
    /// packets still queued for them so their own transfers can be released
    /// too. Used when a serialized packet will never be deserialized.
    pub(super) fn discard_transfers(&mut self, keys: &[String]) -> Vec<String> {
        let mut queued = Vec::new();
        for key in keys {
            let Some(id) = self.ports.iter().find_map(|(&id, port)| {
                (port.owner.is_none() && port.transfer_key.as_ref() == Some(key)).then_some(id)
            }) else {
                continue;
            };
            if let Some(port) = self.ports.remove(&id) {
                self.queued_bytes -= port
                    .messages
                    .iter()
                    .map(|(_, message)| message.len())
                    .sum::<usize>();
                queued.extend(port.messages.into_iter().map(|(_, message)| message.wire));
                if let Some(peer) = port.peer.and_then(|peer| self.ports.get_mut(&peer)) {
                    peer.peer = None;
                }
            }
        }
        queued
    }

    fn ready(&self, owner: Owner) -> Option<u64> {
        self.ports
            .iter()
            .filter(|(_, port)| port.owner == Some(owner) && port.enabled)
            .filter_map(|(&id, port)| port.messages.front().map(|(sequence, _)| (id, *sequence)))
            .min_by_key(|(_, sequence)| *sequence)
            .map(|(id, _)| id)
    }

    fn take(&mut self, owner: Owner) -> Option<(u64, Packet)> {
        let id = self.ready(owner)?;
        let (_, packet) = self.ports.get_mut(&id)?.messages.pop_front()?;
        self.queued_bytes -= packet.len();
        Some((id, packet))
    }

    fn operation(
        &mut self,
        owner: Owner,
        wake: Wake,
        op: &str,
        id: u64,
        payload: Packet,
    ) -> Result<serde_json::Value, &'static str> {
        use serde_json::json;
        match op {
            "create" => {
                if self.ports.len() + 2 > MAX_PORTS {
                    return Err("MessagePort limit exceeded");
                }
                let a = self.next_id + 1;
                let b = a + 1;
                self.next_id = b;
                for (id, peer) in [(a, b), (b, a)] {
                    self.ports.insert(
                        id,
                        Endpoint {
                            owner: Some(owner),
                            transfer_key: None,
                            wake: wake.clone(),
                            peer: Some(peer),
                            enabled: false,
                            messages: VecDeque::new(),
                            broadcast: None,
                        },
                    );
                }
                Ok(json!([a, b]))
            }
            "has" => Ok(json!(self.ready(owner).is_some())),
            "broadcast-open" => {
                if self.ports.len() + 1 > MAX_PORTS {
                    return Err("BroadcastChannel limit exceeded");
                }
                let id = self.next_id + 1;
                self.next_id = id;
                self.ports.insert(
                    id,
                    Endpoint {
                        owner: Some(owner),
                        transfer_key: None,
                        wake,
                        peer: None,
                        enabled: true,
                        messages: VecDeque::new(),
                        broadcast: Some(payload.wire),
                    },
                );
                Ok(json!(id))
            }
            "broadcast-post" => {
                // Every other open channel with the same storage key and name,
                // in creation order; each agent drains its queues in sequence.
                let Some(key) = self
                    .ports
                    .get(&id)
                    .filter(|port| port.owner.is_some_and(|held| held.agent == owner.agent))
                    .and_then(|port| port.broadcast.clone())
                else {
                    return Ok(json!(false));
                };
                let mut destinations: Vec<u64> = self
                    .ports
                    .iter()
                    .filter(|(other, port)| **other != id && port.broadcast.as_ref() == Some(&key))
                    .map(|(&other, _)| other)
                    .collect();
                destinations.sort_unstable();
                let needed = payload.len().saturating_mul(destinations.len());
                if needed > MAX_QUEUED_BYTES.saturating_sub(self.queued_bytes) {
                    return Err("BroadcastChannel queue limit exceeded");
                }
                for destination in destinations {
                    self.queued_bytes += payload.len();
                    self.sequence += 1;
                    let sequence = self.sequence;
                    let port = self.ports.get_mut(&destination).unwrap();
                    let notify = port.messages.is_empty();
                    port.messages.push_back((sequence, payload.clone()));
                    if notify {
                        port.wake.notify();
                    }
                }
                Ok(json!(true))
            }
            "send" => {
                let Some(peer) = self.ports.get_mut(&id) else {
                    return Ok(json!(true));
                };
                if payload.len() > MAX_QUEUED_BYTES.saturating_sub(self.queued_bytes) {
                    return Err("MessagePort queue limit exceeded");
                }
                self.queued_bytes += payload.len();
                self.sequence += 1;
                let notify = peer.enabled && peer.messages.is_empty();
                peer.messages.push_back((self.sequence, payload));
                if notify {
                    peer.wake.notify();
                }
                Ok(json!(true))
            }
            "receive" => {
                // Wire transfers carry an unguessable, single-use capability. An author
                // must not claim another Realm's in-flight endpoint by guessing its ID.
                let Some((&id, port)) = self.ports.iter_mut().find(|(_, port)| {
                    port.owner.is_none() && port.transfer_key.as_ref() == Some(&payload.wire)
                }) else {
                    return Ok(json!(false));
                };
                port.transfer_key = None;
                port.owner = Some(owner);
                port.wake = wake;
                port.enabled = false;
                Ok(json!(id))
            }
            _ => {
                let Some(port) = self
                    .ports
                    .get_mut(&id)
                    .filter(|port| port.owner.is_some_and(|held| held.agent == owner.agent))
                else {
                    return Ok(json!(false));
                };
                match op {
                    "peer" => Ok(json!(port.peer)),
                    "transfer" => {
                        let mut random = [0u8; 16];
                        getrandom::fill(&mut random)
                            .map_err(|_| "MessagePort transfer allocation failed")?;
                        let key: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
                        port.transfer_key = Some(key.clone());
                        port.owner = None;
                        port.wake = Wake::None;
                        port.enabled = false;
                        Ok(json!(key))
                    }
                    "start" => {
                        let notify = !port.enabled && !port.messages.is_empty();
                        port.enabled = true;
                        if notify {
                            port.wake.notify();
                        }
                        Ok(json!(true))
                    }
                    // A closed BroadcastChannel stops receiving, including
                    // messages already queued for it.
                    "broadcast-close" if port.broadcast.is_some() => {
                        if let Some(port) = self.ports.remove(&id) {
                            self.queued_bytes -= port
                                .messages
                                .iter()
                                .map(|(_, message)| message.len())
                                .sum::<usize>();
                        }
                        Ok(json!(true))
                    }
                    "close" => {
                        let peer = port.peer.take();
                        if let Some(peer) = peer.and_then(|peer| self.ports.get_mut(&peer)) {
                            peer.peer = None;
                        }
                        Ok(json!(true))
                    }
                    // Streams #transferrable-streams: a cross-realm transform
                    // disentangles its internal port once it is done. No author
                    // object can reach that port again, so its endpoint and any
                    // messages still queued for it are released at once instead
                    // of when the agent ends.
                    "dispose" => {
                        if let Some(port) = self.ports.remove(&id) {
                            self.queued_bytes -= port
                                .messages
                                .iter()
                                .map(|(_, message)| message.len())
                                .sum::<usize>();
                            if let Some(peer) = port.peer.and_then(|peer| self.ports.get_mut(&peer))
                            {
                                peer.peer = None;
                            }
                        }
                        Ok(json!(true))
                    }
                    _ => Ok(serde_json::Value::Null),
                }
            }
        }
    }
}

/// Bootstrap captures this binding; author code gets only branded MessagePort wrappers.
pub(super) fn call<'s>(
    ctx: &mut Ctx<'s>,
    _this: Value<'s>,
    args: &[Value<'s>],
) -> Result<Value<'s>, Value<'s>> {
    let op = host_arg_string(ctx, args, 0);
    let id = args.get(1).and_then(Value::as_num_opt).unwrap_or(0.0) as u64;
    let payload = if op == "receive" {
        host_arg_string(ctx, args, 1)
    } else if matches!(op.as_str(), "send" | "broadcast-open" | "broadcast-post") {
        host_arg_string(ctx, args, 2)
    } else {
        String::new()
    };
    let realm = ctx.host_job_context();
    if op == "take" {
        // Do not stringify and parse a packet just to pass its shell
        // to the bootstrap. Release the queue lock before allocating.
        let Some((id, packet)) = ctx.host_mut::<HostState>().and_then(|state| {
            let agent = &state.message_ports;
            agent.registry.lock().unwrap().take(Owner {
                agent: agent.id,
                realm,
            })
        }) else {
            return Ok(Value::Null);
        };
        let shared = packet.shared.receive(ctx);
        let wire = ctx.string_from_engine_text(packet.wire);
        return Ok(ctx.make_array(vec![Value::Num(id as f64), wire, shared]));
    }
    let payload = Packet {
        wire: payload,
        shared: SharedBlocks::read(ctx, args.get(3))?,
    };
    let result = {
        let Some(state) = ctx.host_mut::<HostState>() else {
            return Ok(ctx.string(String::from("null")));
        };
        let agent = &state.message_ports;
        let wake = state.task_events.as_ref().map_or_else(
            || agent.wake.clone(),
            |sender| match sender {
                super::TrustJsTaskSender::Page(sender) => Wake::Page(sender.downgrade()),
                super::TrustJsTaskSender::Worker(inbox) => Wake::Worker(inbox.clone()),
            },
        );
        agent.registry.lock().unwrap().operation(
            Owner {
                agent: agent.id,
                realm,
            },
            wake,
            &op,
            id,
            payload,
        )
    };
    match result {
        // Serialized messages are DOM engine text (see `host_arg_string`).
        Ok(value) => Ok(ctx.string_from_engine_text(value.to_string())),
        Err(message) => Err(ctx.make_error("QuotaExceededError", message)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_buffer_clone_dropped_message_releases_attachments() {
        let agent = Agent::default();
        let owner = Owner {
            agent: agent.id,
            realm: 12,
        };
        let empty = Packet {
            wire: String::new(),
            shared: SharedBlocks::default(),
        };
        let record = Arc::new(SharedRecord {
            cluster: 7,
            buffers: vec![trust_js::Engine::new().scope(|cx| {
                let value = cx
                    .eval_value("new SharedArrayBuffer(4096)")
                    .unwrap()
                    .expect("buffer");
                cx.shared_buffer(&value).unwrap()
            })],
            bytes: 4096,
        });
        let weak = Arc::downgrade(&record);
        let packet = Packet {
            wire: "a".to_owned(),
            shared: SharedBlocks(Some(record)),
        };
        {
            let mut registry = agent.registry.lock().unwrap();
            let ids = registry
                .operation(owner, Wake::None, "create", 0, empty)
                .unwrap();
            let port = ids[1].as_u64().unwrap();
            registry
                .operation(owner, Wake::None, "send", port, packet)
                .unwrap();
            assert!(weak.upgrade().is_some());
            assert_eq!(registry.queued_bytes, 4097);
        }
        agent.release(Some(owner.realm));
        assert!(weak.upgrade().is_none());
        assert_eq!(agent.registry.lock().unwrap().queued_bytes, 0);
    }
}
