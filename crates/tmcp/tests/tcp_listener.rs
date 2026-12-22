//! The TCP listener of a server.

#[cfg(test)]
mod tests {
    use std::{net::SocketAddr, sync::OnceLock, time::Duration};

    use async_trait::async_trait;
    use tmcp::{
        Client, ClientCtx, ClientHandler, Result, Server, ServerCtx, ServerHandler,
        schema::{ServerDescription, ServerNotification, SupportedProtocolVersions},
    };
    use tokio::{net::TcpStream, sync::mpsc, time::timeout};

    /// A server that offers nothing, and whose instructions are the address
    /// that `on_connect` saw.
    #[derive(Default)]
    struct Bare(OnceLock<String>);

    #[async_trait]
    impl ServerHandler for Bare {
        async fn on_connect(&self, _ctx: &ServerCtx, remote_addr: &str) -> Result<()> {
            self.0.set(remote_addr.to_owned()).expect("one connection");
            Ok(())
        }

        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            let addr = self.0.get().cloned().unwrap_or_default();
            Ok(ServerDescription::new("tcp-bare")
                .with_tools_list_changed()
                .with_instructions(addr))
        }
    }

    /// Connect a client to `addr`, and check that it is served.
    async fn connect(addr: &str) -> Client {
        let mut client = Client::new("tcp-test", "0.1.0");
        let server = client.connect_tcp(addr).await.expect("connect");
        assert_eq!(server.server_info.expect("identity").name, "tcp-bare");
        let peer = server.instructions.expect("the address of the client");
        peer.parse::<SocketAddr>().expect(&peer);
        client
    }

    #[tokio::test]
    async fn stopping_a_listener_keeps_its_open_connections() {
        let listener = Server::new(Bare::default)
            .serve_tcp("127.0.0.1:0")
            .await
            .expect("serve");
        let addr = listener.bound_addr.to_string();
        let client = connect(&addr).await;

        listener.stop().await.expect("stop");

        assert!(TcpStream::connect(&addr).await.is_err());
        client.ping().await.expect("the connection goes on");
    }

    /// A client that reports the changes of the tool list.
    struct Watcher(mpsc::UnboundedSender<()>);

    #[async_trait]
    impl ClientHandler for Watcher {
        async fn notification(
            &self,
            _ctx: &ClientCtx,
            notification: ServerNotification,
        ) -> Result<()> {
            if matches!(notification, ServerNotification::ToolListChanged { .. }) {
                self.0.send(()).expect("the test runs");
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_listener_notifies_the_clients_of_its_connections() {
        let listener = Server::new(Bare::default)
            .serve_tcp("127.0.0.1:0")
            .await
            .expect("serve");
        let addr = listener.bound_addr.to_string();
        let mut clients = Vec::new();
        for _ in 0..2 {
            let (changed, changes) = mpsc::unbounded_channel();
            let mut client = Client::new("tcp-test", "0.1.0")
                .with_handler(Watcher(changed))
                .with_protocol_versions(SupportedProtocolVersions::legacy_only());
            client.connect_tcp(&addr).await.expect("connect");
            clients.push((client, changes));
        }
        listener.send_server_notification(&ServerNotification::tool_list_changed());
        for (_client, changes) in &mut clients {
            timeout(Duration::from_secs(5), changes.recv())
                .await
                .expect("in time")
                .expect("a change");
        }
    }

    #[tokio::test]
    async fn a_listener_outlives_its_handle() {
        let listener = Server::new(Bare::default)
            .serve_tcp("127.0.0.1:0")
            .await
            .expect("serve");
        let addr = listener.bound_addr.to_string();
        drop(listener);
        connect(&addr).await;
    }
}
