//! Shared bounded WebSocket delivery for client sessions and SyncPlay.
use axum::http::StatusCode;
use serde::Serialize;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Instant,
};
use tokio::sync::mpsc;
use uuid::Uuid;

pub const OUTBOUND_CAPACITY: usize = 64;

/// Sockets one session may hold at once. Clients need two; the bound only stops
/// a misbehaving one from accumulating them.
const MAX_CONNECTIONS: usize = 8;

/// The live sockets of each client session.
///
/// A session can hold several, as it can on Jellyfin. This is not a courtesy:
/// Jellyfin Web 12's SDK reconnects a socket it has just replaced, so one device
/// routinely holds two. Allowing only one makes them evict each other, and since
/// every eviction triggers a reconnect one second later, they never stop.
///
/// Messages go to the socket the client used most recently, never to all of
/// them, because the sockets of one client share their message handlers and
/// would act on every copy.
#[derive(Clone, Default)]
pub struct ConnectionHub(Arc<Mutex<HashMap<String, Vec<Connection>>>>);
struct Connection {
    generation: Uuid,
    sender: mpsc::Sender<String>,
    last_active: Instant,
}

impl ConnectionHub {
    pub fn register(&self, id: String, sender: mpsc::Sender<String>) -> Uuid {
        let generation = Uuid::new_v4();
        let mut sessions = self.0.lock().unwrap();
        let connections = sessions.entry(id).or_default();
        connections.retain(|c| !c.sender.is_closed());
        if connections.len() >= MAX_CONNECTIONS {
            if let Some(oldest) = (0..connections.len()).min_by_key(|i| connections[*i].last_active)
            {
                connections.remove(oldest);
            }
        }
        connections.push(Connection {
            generation,
            sender,
            last_active: Instant::now(),
        });
        generation
    }

    /// Forget one socket. Returns whether that left the session without any,
    /// which is what makes the client disconnected.
    pub fn unregister(&self, id: &str, generation: Uuid) -> bool {
        let mut sessions = self.0.lock().unwrap();
        let Some(connections) = sessions.get_mut(id) else {
            return false;
        };
        let before = connections.len();
        connections.retain(|c| c.generation != generation);
        if connections.len() == before || connections.iter().any(|c| !c.sender.is_closed()) {
            return false;
        }
        sessions.remove(id);
        true
    }

    pub fn remove(&self, id: &str) {
        self.0.lock().unwrap().remove(id);
    }

    /// Whether this socket is still registered: it is not once its session has
    /// ended or it was dropped to respect `MAX_CONNECTIONS`.
    pub fn is_current(&self, id: &str, generation: Uuid) -> bool {
        self.0.lock().unwrap().get(id).is_some_and(|connections| {
            connections
                .iter()
                .any(|c| c.generation == generation && !c.sender.is_closed())
        })
    }

    pub fn is_connected(&self, id: &str) -> bool {
        self.0
            .lock()
            .unwrap()
            .get(id)
            .is_some_and(|connections| connections.iter().any(|c| !c.sender.is_closed()))
    }

    #[cfg(test)]
    pub fn connection_count(&self, id: &str) -> usize {
        self.0.lock().unwrap().get(id).map_or(0, Vec::len)
    }

    /// Note that the client used this socket, making it the one `send` prefers.
    pub fn mark_active(&self, id: &str, generation: Uuid) {
        if let Some(connection) = self
            .0
            .lock()
            .unwrap()
            .get_mut(id)
            .and_then(|connections| connections.iter_mut().find(|c| c.generation == generation))
        {
            connection.last_active = Instant::now();
        }
    }

    /// Send to the client, over whichever socket it used most recently.
    pub fn send<T: Serialize>(
        &self,
        id: &str,
        message_type: &str,
        data: &T,
    ) -> Result<(), StatusCode> {
        self.deliver(id, None, message_type, data)
    }

    /// Send over one particular socket, for what concerns that socket alone:
    /// its keep-alives and the subscriptions made on it.
    pub fn send_on<T: Serialize>(
        &self,
        id: &str,
        generation: Uuid,
        message_type: &str,
        data: &T,
    ) -> Result<(), StatusCode> {
        self.deliver(id, Some(generation), message_type, data)
    }

    fn deliver<T: Serialize>(
        &self,
        id: &str,
        generation: Option<Uuid>,
        message_type: &str,
        data: &T,
    ) -> Result<(), StatusCode> {
        let text = serde_json::to_string(&serde_json::json!({
            "MessageType": message_type, "MessageId": Uuid::new_v4().simple().to_string(), "Data": data
        })).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let sessions = self.0.lock().unwrap();
        let connection = sessions
            .get(id)
            .into_iter()
            .flatten()
            .filter(|c| !c.sender.is_closed())
            .filter(|c| generation.is_none_or(|wanted| c.generation == wanted))
            .max_by_key(|c| c.last_active)
            .ok_or(StatusCode::CONFLICT)?;
        connection
            .sender
            .try_send(text)
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => StatusCode::SERVICE_UNAVAILABLE,
                mpsc::error::TrySendError::Closed(_) => StatusCode::CONFLICT,
            })
    }
}
