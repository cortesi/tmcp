//! A server whose messages the test scripts.

use std::time::Duration;

use serde_json::{Value, json};
use tmcp::{
    Client, ClientHandler,
    schema::{Era, SupportedProtocolVersions},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, duplex},
    join,
    time::timeout,
};

/// How long a test waits for something that must happen.
pub const PROMPT: Duration = Duration::from_secs(5);

/// The server end of a connection, which the test scripts.
pub struct Peer {
    /// The lines that the client writes.
    pub lines: Lines<BufReader<DuplexStream>>,
    /// Where the server writes.
    pub writer: DuplexStream,
}

impl Peer {
    /// Receive the next message of the client.
    pub async fn recv(&mut self) -> Value {
        let line = timeout(PROMPT, self.lines.next_line())
            .await
            .expect("a message in time")
            .expect("read")
            .expect("an open connection");
        serde_json::from_str(&line).expect("a JSON message")
    }

    /// Send one message.
    pub async fn send(&mut self, message: Value) {
        self.writer
            .write_all(format!("{message}\n").as_bytes())
            .await
            .expect("write");
    }

    /// Answer the request `id` with `result`.
    pub async fn answer(&mut self, id: &Value, result: Value) {
        self.send(json!({"jsonrpc": "2.0", "id": id, "result": result}))
            .await;
    }

    /// Receive a `method` request, answer it with `result`, and return it.
    pub async fn serve(&mut self, method: &str, result: Value) -> Value {
        let request = self.recv().await;
        assert_eq!(request["method"], method, "{request}");
        self.answer(&request["id"], result).await;
        request
    }

    /// Send the notification `method`.
    pub async fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}))
            .await;
    }

    /// Receive a listen request, acknowledge it, and return its ID.
    pub async fn acknowledge(&mut self) -> Value {
        let listen = self.recv().await;
        assert_eq!(listen["method"], "subscriptions/listen", "{listen}");
        let filter = listen["params"]["notifications"].clone();
        self.notify(
            "notifications/subscriptions/acknowledged",
            json!({"_meta": tag(&listen["id"]), "notifications": filter}),
        )
        .await;
        listen["id"].clone()
    }

    /// Return the result of `server/discover`.
    fn discovery() -> Value {
        json!({
            "resultType": "complete",
            "supportedVersions": ["2026-07-28"],
            "capabilities": Self::capabilities(),
            "ttlMs": 0,
            "cacheScope": "private"
        })
    }

    /// Return the server capabilities of the script.
    fn capabilities() -> Value {
        json!({
            "tools": {"listChanged": true},
            "resources": {"subscribe": true}
        })
    }
}

/// Return the `_meta` that tags a message of the subscription `id`.
pub fn tag(id: &Value) -> Value {
    json!({"io.modelcontextprotocol/subscriptionId": id})
}

/// Connect `client` to a scripted server of `era`, over streams of
/// `buffer` bytes.
pub async fn connect<C: ClientHandler + 'static>(
    client: Client<C>,
    era: Era,
    buffer: usize,
) -> (Client<C>, Peer) {
    let (server_reader, client_writer) = duplex(buffer);
    let (client_reader, writer) = duplex(buffer);
    let mut peer = Peer {
        lines: BufReader::new(server_reader).lines(),
        writer,
    };
    let mut client = client.with_protocol_versions(match era {
        Era::Modern => SupportedProtocolVersions::modern_only(),
        Era::Legacy => SupportedProtocolVersions::legacy_only(),
    });
    let script = async {
        if era == Era::Modern {
            peer.serve("server/discover", Peer::discovery()).await;
        } else {
            let result = json!({
                "protocolVersion": "2025-11-25",
                "capabilities": Peer::capabilities(),
                "serverInfo": {"name": "scripted", "version": "1"}
            });
            peer.serve("initialize", result).await;
            assert_eq!(peer.recv().await["method"], "notifications/initialized");
        }
    };
    let (connected, ()) = join!(client.connect_stream(client_reader, client_writer), script);
    connected.expect("connect");
    (client, peer)
}

/// Connect a default client.
pub async fn connected(era: Era) -> (Client, Peer) {
    connect(Client::new("client", "1"), era, 64 * 1024).await
}

/// Make a ping round trip. The client has then read everything that the
/// server sent before.
pub async fn ping<C: ClientHandler + 'static>(client: &Client<C>, peer: &mut Peer) {
    let (pong, ()) = join!(client.ping(), async {
        if client.era() == Some(Era::Modern) {
            peer.serve("server/discover", Peer::discovery()).await;
        } else {
            peer.serve("ping", json!({})).await;
        }
    });
    pong.expect("ping");
}
