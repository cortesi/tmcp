//! The TCP listener of a server.

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use tmcp::{Client, Result, Server, ServerCtx, ServerHandler, schema::ServerDescription};
    use tokio::net::TcpStream;

    /// A server that offers nothing.
    struct Bare;

    #[async_trait]
    impl ServerHandler for Bare {
        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("tcp-bare"))
        }
    }

    /// Connect a client to `addr`, and check that it is served.
    async fn connect(addr: &str) -> Client {
        let mut client = Client::new("tcp-test", "0.1.0");
        let server = client.connect_tcp(addr).await.expect("connect");
        assert_eq!(server.server_info.expect("identity").name, "tcp-bare");
        client
    }

    #[tokio::test]
    async fn stopping_a_listener_keeps_its_open_connections() {
        let listener = Server::new(|| Bare)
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
        let listener = Server::new(|| Bare)
            .serve_tcp("127.0.0.1:0")
            .await
            .expect("serve");
        let addr = listener.bound_addr.to_string();
        drop(listener);
        connect(&addr).await;
    }
}
