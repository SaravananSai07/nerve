//! A single JSON-RPC connection to the app server that actually owns the
//! threads. A new stdio server cannot see another owner's live set. It only
//! reads, except for explicit user actions (see `actions`) on the automatic
//! local socket; a pinned server stays read-only.
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::UnixStream;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{protocol::WebSocketConfig, Message};
use tokio_tungstenite::{client_async_with_config, WebSocketStream};

use super::id;

const DEADLINE: Duration = Duration::from_secs(4);
const MAX_FRAME: usize = 1024 * 1024;

pub(super) struct Client {
    socket: WebSocketStream<UnixStream>,
    seq: u64,
    // Hints, not events to replay. Always verify membership with loaded/list.
    pub(super) dirty: BTreeSet<String>,
    /// Loaded IDs whose idle outcome is still unknown, and whether a turn was
    /// seen running. Pruned to the roster on every reconciliation.
    pub(super) unsettled: BTreeMap<String, bool>,
    /// Loaded IDs confirmed as internal helpers on this connection. Pruned
    /// to the live set, so bounded by MAX_THREADS; cleared on full refresh.
    pub(super) hidden: BTreeSet<String>,
    /// JSON-RPC error code of the last call, if it failed on the server.
    pub(super) error: Option<i64>,
}

impl Client {
    pub(super) async fn connect(path: &Path) -> Result<Self> {
        ensure!(path.is_absolute(), "expected an absolute socket path");
        let meta = path.metadata()?;
        let uid = nix::unistd::geteuid().as_raw();
        ensure!(meta.file_type().is_socket() && meta.uid() == uid, "not a socket owned by this user");
        let mut client = timeout(DEADLINE, async {
            let stream = UnixStream::connect(path).await?;
            ensure!(stream.peer_cred()?.uid() == uid, "different user");
            let config = WebSocketConfig::default()
                .max_message_size(Some(MAX_FRAME))
                .max_frame_size(Some(MAX_FRAME))
                .read_buffer_size(8192)
                .write_buffer_size(8192);
            let (socket, _) = client_async_with_config("ws://localhost/", stream, Some(config)).await?;
            Ok::<_, anyhow::Error>(Self {
                socket,
                seq: 0,
                dirty: BTreeSet::new(),
                unsettled: BTreeMap::new(),
                hidden: BTreeSet::new(),
                error: None,
            })
        })
        .await??;
        client
            .call("initialize", json!({"clientInfo":{"name":"nerve","version":env!("CARGO_PKG_VERSION")}}))
            .await?
            .context("initialization rejected")?;
        timeout(DEADLINE, client.socket.send(Message::text(r#"{"method":"initialized"}"#))).await??;
        Ok(client)
    }

    /// No concurrent RPCs. A missing result (server error) is different from
    /// losing the connection, e.g. a new thread with no stored history yet.
    pub(super) async fn call(&mut self, method: &str, params: Value) -> Result<Option<Value>> {
        self.seq += 1;
        let request = json!({"id":self.seq,"method":method,"params":params});
        timeout(DEADLINE, async {
            self.socket.send(Message::text(request.to_string())).await?;
            loop {
                if let Some(mut response) = self.receive().await? {
                    if response["id"].as_u64() == Some(self.seq) {
                        self.error = response["error"]["code"].as_i64();
                        return Ok(response.get_mut("result").map(Value::take));
                    }
                }
            }
        })
        .await?
    }

    /// Record invalidations even while awaiting a response. In particular, a
    /// server request with the same numeric ID is *not* a reply or ours to answer.
    pub(super) async fn receive(&mut self) -> Result<Option<Value>> {
        let message = self.socket.next().await.context("disconnected")??;
        let text = match message {
            Message::Text(text) => text,
            Message::Close(_) => anyhow::bail!("closed"),
            _ => return Ok(None),
        };
        let msg: Value = serde_json::from_str(&text)?;
        let Some(method) = msg["method"].as_str() else { return Ok(Some(msg)) };
        if matches!(
            method,
            "thread/started" | "thread/closed" | "thread/status/changed" | "thread/name/updated" | "turn/completed"
        ) {
            let p = &msg["params"];
            if let Some(key) = id(&p["threadId"]).or_else(|| id(&p["thread"]["id"])) {
                // A known helper's status, name or turn noise changes nothing.
                // Starting, closing or unloading could reopen the ID: recheck.
                let reopen = matches!(method, "thread/started" | "thread/closed") || p["status"]["type"] == "notLoaded";
                if !reopen && self.hidden.contains(&key) {
                    return Ok(None);
                }
                self.hidden.remove(&key);
                if self.dirty.len() < super::MAX_THREADS {
                    self.dirty.insert(key);
                }
            }
        }
        Ok(None)
    }
}
