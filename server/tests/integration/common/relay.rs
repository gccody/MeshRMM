//! TURN clients for the tests of the built-in TURN server.
use std::{net::SocketAddr, sync::Arc, time::Duration};

use turn::client::{Client, ClientConfig};
use webrtc_util::Conn;

/// A TURN client with a session's credentials, on a loopback socket.
pub async fn turn_client(server: SocketAddr, username: &str, password: &str) -> Client {
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let client = Client::new(ClientConfig {
        stun_serv_addr: server.to_string(),
        turn_serv_addr: server.to_string(),
        username: username.to_owned(),
        password: password.to_owned(),
        realm: String::new(),
        software: String::new(),
        rto_in_ms: 0,
        conn: Arc::new(socket),
        vnet: None,
    })
    .await
    .unwrap();
    client.listen().await.unwrap();
    client
}

/// Whether a datagram gets from one relay to the other. Each side keeps
/// sending, so both have the permission the other's packets need.
pub async fn relays_between(one: &impl Conn, two: &impl Conn) -> bool {
    let (one_address, two_address) = (one.local_addr().unwrap(), two.local_addr().unwrap());
    let mut buffer = [0; 64];
    for _ in 0..10 {
        let _ = two.send_to(b"knock", one_address).await;
        let _ = one.send_to(b"hello", two_address).await;
        while let Ok(Ok((length, from))) =
            tokio::time::timeout(Duration::from_millis(200), two.recv_from(&mut buffer)).await
        {
            // Knocks from the other side, if the two were checked the other
            // way round before.
            if &buffer[..length] == b"knock" {
                continue;
            }
            assert_eq!(&buffer[..length], b"hello");
            assert_eq!(from, one_address);
            return true;
        }
    }
    false
}
