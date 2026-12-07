//! 客户端广播表：把事件行转发给所有已连接客户端。
//!
//! 只处理转发，不认识播放器命令；连接的生命周期（Unix socket / Windows
//! 命名管道）在 crate::ipc::transport，server 负责把请求接到 Engine 上。

use std::sync::{Mutex, mpsc};

#[derive(Default)]
struct HubState {
    next_id: u64,
    clients: Vec<(u64, mpsc::Sender<String>)>,
}

/// 所有已连接客户端的出站队列。事件广播只发文本行，不写连接本身，
/// 避免广播线程与连接线程争用同一个流。
#[derive(Default)]
pub(crate) struct Hub {
    state: Mutex<HubState>,
}

impl Hub {
    /// 返回 (客户端 id, 回复用 sender, 出站 receiver)，并登记到广播表。
    pub(crate) fn subscribe(&self) -> (u64, mpsc::Sender<String>, mpsc::Receiver<String>) {
        let (tx, rx) = mpsc::channel();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let id = state.next_id;
        state.next_id += 1;
        state.clients.push((id, tx.clone()));
        (id, tx, rx)
    }

    pub(crate) fn unsubscribe(&self, id: u64) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.clients.retain(|(client_id, _)| *client_id != id);
    }

    /// 顺带清掉已断开的客户端；没有客户端时是空操作。
    pub(crate) fn broadcast(&self, line: &str) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .clients
            .retain(|(_, tx)| tx.send(line.to_string()).is_ok());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hub_broadcasts_and_drops_disconnected_clients() {
        let hub = Hub::default();
        let (id, tx, rx) = hub.subscribe();
        hub.broadcast("EVENT end");
        assert_eq!(rx.recv().unwrap(), "EVENT end");
        hub.unsubscribe(id);
        drop(tx);
        hub.broadcast("EVENT shutdown");
        assert!(rx.try_recv().is_err());
    }
}
