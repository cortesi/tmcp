//! The TCP listener of a server.

#[cfg(test)]
mod tests {
    use std::{net::SocketAddr, sync::OnceLock};

    use async_trait::async_trait;
    use tmcp::{Client, Result, Server, ServerCtx, ServerHandler, schema::ServerDescription};
    use tokio::net::TcpStream;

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
            Ok(ServerDescription::new("tcp-bare").with_instructions(addr))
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
