use std::net::IpAddr;
use std::str::FromStr;

use tokio::net::UdpSocket;
use tokio::time::{Duration, Instant};
use util::vnet::net::*;

use super::*;
use crate::proto::channum::{MAX_CHANNEL_NUMBER, MIN_CHANNEL_NUMBER};
use crate::relay::relay_none::*;

const STATIC_KEY: &str = "ABC";

#[tokio::test]
async fn test_allocation_lifetime_parsing() -> Result<()> {
    let lifetime = Lifetime(Duration::from_secs(5));

    let mut m = Message::new();
    let lifetime_duration = allocation_lifetime(&m);

    assert_eq!(
        lifetime_duration, DEFAULT_LIFETIME,
        "Allocation lifetime should be default time duration"
    );

    lifetime.add_to(&mut m)?;

    let lifetime_duration = allocation_lifetime(&m);
    assert_eq!(
        lifetime_duration, lifetime.0,
        "Expect lifetime_duration is {lifetime}, but {lifetime_duration:?}"
    );

    Ok(())
}

#[tokio::test]
async fn test_allocation_lifetime_overflow() -> Result<()> {
    let lifetime = Lifetime(MAXIMUM_ALLOCATION_LIFETIME * 2);

    let mut m2 = Message::new();
    lifetime.add_to(&mut m2)?;

    let lifetime_duration = allocation_lifetime(&m2);
    assert_eq!(
        lifetime_duration, DEFAULT_LIFETIME,
        "Expect lifetime_duration is {DEFAULT_LIFETIME:?}, but {lifetime_duration:?}"
    );

    Ok(())
}

struct TestAuthHandler;
impl AuthHandler for TestAuthHandler {
    fn auth_handle(&self, _username: &str, _realm: &str, _src_addr: SocketAddr) -> Result<Vec<u8>> {
        Ok(STATIC_KEY.as_bytes().to_vec())
    }
}

#[tokio::test]
async fn test_allocation_lifetime_deletion_zero_lifetime() -> Result<()> {
    //env_logger::init();

    let l = Arc::new(UdpSocket::bind("0.0.0.0:0").await?);

    let allocation_manager = Arc::new(Manager::new(ManagerConfig {
        relay_addr_generator: Box::new(RelayAddressGeneratorNone {
            address: "0.0.0.0".to_owned(),
            net: Arc::new(Net::new(None)),
        }),
        alloc_close_notify: None,
    }));

    let socket = SocketAddr::new(IpAddr::from_str("127.0.0.1")?, 5000);

    let mut r = Request::new(l, socket, allocation_manager, Arc::new(TestAuthHandler {}));

    {
        let mut nonces = r.nonces.lock().await;
        nonces.insert(STATIC_KEY.to_owned(), Instant::now());
    }

    let five_tuple = FiveTuple {
        src_addr: r.src_addr,
        dst_addr: r.conn.local_addr()?,
        protocol: PROTO_UDP,
    };

    r.allocation_manager
        .create_allocation(
            five_tuple,
            Arc::clone(&r.conn),
            0,
            Duration::from_secs(3600),
            TextAttribute::new(ATTR_USERNAME, "user".into()),
            true,
        )
        .await?;
    assert!(r
        .allocation_manager
        .get_allocation(&five_tuple)
        .await
        .is_some());

    let mut m = Message::new();
    Lifetime::default().add_to(&mut m)?;
    MessageIntegrity(STATIC_KEY.as_bytes().to_vec()).add_to(&mut m)?;
    Nonce::new(ATTR_NONCE, STATIC_KEY.to_owned()).add_to(&mut m)?;
    Realm::new(ATTR_REALM, STATIC_KEY.to_owned()).add_to(&mut m)?;
    Username::new(ATTR_USERNAME, STATIC_KEY.to_owned()).add_to(&mut m)?;

    r.handle_refresh_request(&m).await?;
    assert!(r
        .allocation_manager
        .get_allocation(&five_tuple)
        .await
        .is_none());

    Ok(())
}

/// A ChannelBind request for `number` and `peer`, signed as the other tests
/// sign theirs.
fn channel_bind(number: u16, peer: SocketAddr) -> Result<Message> {
    let mut m = Message::new();
    m.build(&[
        Box::new(TransactionId::new()),
        Box::new(MessageType::new(METHOD_CHANNEL_BIND, CLASS_REQUEST)),
        Box::new(ChannelNumber(number)),
        Box::new(PeerAddress {
            ip: peer.ip(),
            port: peer.port(),
        }),
        Box::new(Username::new(ATTR_USERNAME, STATIC_KEY.to_owned())),
        Box::new(Realm::new(ATTR_REALM, STATIC_KEY.to_owned())),
        Box::new(Nonce::new(ATTR_NONCE, STATIC_KEY.to_owned())),
        Box::new(MessageIntegrity(STATIC_KEY.as_bytes().to_vec())),
    ])?;
    Ok(m)
}

/// The next message the server sent `client`.
async fn answer(client: &UdpSocket) -> Result<Message> {
    let mut buffer = vec![0; 1500];
    let (length, _) = tokio::time::timeout(Duration::from_secs(5), client.recv_from(&mut buffer))
        .await
        .expect("the server answers")?;
    let mut answer = Message::new();
    answer.unmarshal_binary(&buffer[..length])?;
    Ok(answer)
}

/// MeshRMM: a channel number that ChannelData can't carry is refused with 400
/// (Bad Request) and binds nothing. MeshRMM's `turn_server` fuzz target found
/// the server binding 0x09BD and then sending the client an empty datagram
/// from the peer as `09 BD 00 00`, which is neither ChannelData nor STUN.
#[tokio::test]
async fn test_channel_bind_refuses_numbers_channel_data_cannot_carry() -> Result<()> {
    let server = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
    let client = UdpSocket::bind("127.0.0.1:0").await?;
    let allocation_manager = Arc::new(Manager::new(ManagerConfig {
        relay_addr_generator: Box::new(RelayAddressGeneratorNone {
            address: "127.0.0.1".to_owned(),
            net: Arc::new(Net::new(None)),
        }),
        alloc_close_notify: None,
    }));
    let mut r = Request::new(
        server,
        client.local_addr()?,
        allocation_manager,
        Arc::new(TestAuthHandler {}),
    );
    r.nonces
        .lock()
        .await
        .insert(STATIC_KEY.to_owned(), Instant::now());
    let five_tuple = FiveTuple {
        src_addr: r.src_addr,
        dst_addr: r.conn.local_addr()?,
        protocol: PROTO_UDP,
    };
    let allocation = r
        .allocation_manager
        .create_allocation(
            five_tuple,
            Arc::clone(&r.conn),
            0,
            Duration::from_secs(3600),
            TextAttribute::new(ATTR_USERNAME, "user".into()),
            true,
        )
        .await?;

    let peer = SocketAddr::new(IpAddr::from_str("127.0.0.1")?, 6000);
    for number in [
        0x0000,
        0x09BD,
        MIN_CHANNEL_NUMBER - 1,
        MAX_CHANNEL_NUMBER + 1,
        0xFFFF,
    ] {
        let result = r
            .handle_channel_bind_request(&channel_bind(number, peer)?)
            .await;
        assert!(
            matches!(result, Err(Error::ErrInvalidChannelNumber)),
            "{number:#06x}: {result:?}"
        );
        let refused = answer(&client).await?;
        assert_eq!(
            refused.typ,
            MessageType::new(METHOD_CHANNEL_BIND, CLASS_ERROR_RESPONSE),
            "{number:#06x}"
        );
        let mut code = ErrorCodeAttribute::default();
        code.get_from(&refused)?;
        assert!(code.code == CODE_BAD_REQUEST, "{number:#06x}: {code}");
        assert_eq!(
            allocation.get_channel_addr(&ChannelNumber(number)).await,
            None
        );
    }

    // The first and last numbers ChannelData carries still bind, each to a
    // peer of its own.
    for (number, port) in [(MIN_CHANNEL_NUMBER, 6001), (MAX_CHANNEL_NUMBER, 6002)] {
        let peer = SocketAddr::new(peer.ip(), port);
        r.handle_channel_bind_request(&channel_bind(number, peer)?)
            .await?;
        assert_eq!(
            answer(&client).await?.typ,
            MessageType::new(METHOD_CHANNEL_BIND, CLASS_SUCCESS_RESPONSE),
            "{number:#06x}"
        );
        assert_eq!(
            allocation.get_channel_addr(&ChannelNumber(number)).await,
            Some(peer)
        );
    }
    Ok(())
}

#[test]
fn test_stateless_nonces() -> Result<()> {
    let nonce = build_nonce()?;
    assert!(nonce_is_fresh(&nonce));
    assert!(nonce.len() < 128, "STUN nonces are under 128 characters");

    let mut forged = nonce.clone().into_bytes();
    let last = forged.len() - 1;
    forged[last] = if forged[last] == b'0' { b'1' } else { b'0' };
    assert!(!nonce_is_fresh(std::str::from_utf8(&forged).unwrap()));

    let expired = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)?
        .as_secs()
        - NONCE_LIFETIME.as_secs();
    let tag = hmac::sign(nonce_key(), &expired.to_be_bytes());
    assert!(!nonce_is_fresh(&format!("{expired:016x}{}", hex(tag.as_ref()))));

    for nonce in ["", "short", "zzzzzzzzzzzzzzzz", "é"] {
        assert!(!nonce_is_fresh(nonce));
    }
    Ok(())
}
