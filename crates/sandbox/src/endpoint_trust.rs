//! A verdict about one TLS endpoint, from a handshake the daemon makes itself.
//!
//! [`endpoint_trust`] reaches the endpoint through the exit a session's traffic takes to it (the
//! organization's upstream proxy for a public host when one is configured, straight otherwise)
//! and checks the certificate the endpoint presents against [`CaBundle::root_store`], the roots a
//! session is given. The platform verifier never takes part, so the verdict says what a session
//! sees: an endpoint behind a TLS-inspecting proxy whose issuer the roots lack is
//! [`EndpointTrust::UnknownIssuer`], read from the handshake error's type.
//!
//! It takes nothing of a session, so a caller can ask it after a session failed or before one
//! starts. Not a gate: the engine asks it only after a session failed with no cause the proxy or
//! the CLI's protocol names. Rejected alternative: reading a CLI's error text for words such as
//! "certificate", which change with every CLI release and misname failures that merely mention
//! them.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpStream;
use tokio_rustls::rustls;
use tokio_rustls::rustls::pki_types::ServerName;

use crate::ca_bundle::CaBundle;
use crate::proxy::{connect_first_reachable, UpstreamFailure, UpstreamProxy};

/// One endpoint a session reaches over TLS, and the exit its traffic leaves the machine by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsEndpoint {
    /// The host the session names: what the certificate must be issued for.
    pub host: String,
    /// The TCP port.
    pub port: u16,
    /// How a connection to the endpoint leaves the machine.
    pub exit: Exit,
}

/// How a connection to an endpoint leaves the machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Exit {
    /// Straight to the endpoint's address.
    Direct,
    /// Through a `CONNECT` tunnel of the organization's upstream proxy.
    UpstreamProxy(UpstreamProxy),
}

/// What a handshake with an endpoint found.
#[derive(Debug, Clone, PartialEq)]
pub enum EndpointTrust {
    /// The endpoint presented a certificate the roots trust, for its host.
    Trusted,
    /// The endpoint presented a certificate whose issuer the roots do not hold.
    UnknownIssuer,
    /// No verdict about the certificate: the endpoint was not reached, or the handshake failed
    /// for a reason other than its issuer.
    NoAnswer(NoAnswer),
}

/// Why a handshake gave no verdict about an endpoint's certificate.
#[derive(Debug, Clone, PartialEq)]
pub enum NoAnswer {
    /// The host is not a name or address a certificate can be checked for.
    InvalidName,
    /// The host did not resolve.
    Dns,
    /// No address of the host accepted a connection.
    Connect(std::io::ErrorKind),
    /// The upstream proxy opened no tunnel to the host.
    UpstreamProxy(UpstreamFailure),
    /// The connection broke during the handshake.
    Io(std::io::ErrorKind),
    /// The handshake failed for a reason other than the certificate's issuer.
    Handshake(rustls::Error),
    /// The verdict took longer than the time the caller gave it.
    TimedOut,
}

/// The verdict about `endpoint` within `timeout`: a TLS handshake through its exit, checked
/// against `roots`.
pub async fn endpoint_trust(
    endpoint: &TlsEndpoint,
    roots: &CaBundle,
    timeout: Duration,
) -> EndpointTrust {
    tokio::time::timeout(timeout, handshake(endpoint, roots, timeout))
        .await
        .unwrap_or(EndpointTrust::NoAnswer(NoAnswer::TimedOut))
}

async fn handshake(endpoint: &TlsEndpoint, roots: &CaBundle, timeout: Duration) -> EndpointTrust {
    let host = endpoint.host.trim_start_matches('[').trim_end_matches(']');
    let Ok(name) = ServerName::try_from(host.to_string()) else {
        return EndpointTrust::NoAnswer(NoAnswer::InvalidName);
    };
    let stream = match &endpoint.exit {
        Exit::Direct => match connect_direct(host, endpoint.port, timeout).await {
            Ok(stream) => stream,
            Err(why) => return EndpointTrust::NoAnswer(why),
        },
        Exit::UpstreamProxy(proxy) => match proxy.tunnel(host, endpoint.port, timeout).await {
            Ok(stream) => stream,
            Err(failure) => return EndpointTrust::NoAnswer(NoAnswer::UpstreamProxy(failure)),
        },
    };
    let config = match rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    {
        Ok(builder) => builder
            .with_root_certificates(roots.root_store())
            .with_no_client_auth(),
        Err(error) => return EndpointTrust::NoAnswer(NoAnswer::Handshake(error)),
    };
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    match connector.connect(name, stream).await {
        Ok(_) => EndpointTrust::Trusted,
        Err(error) => match error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<rustls::Error>())
        {
            Some(rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer)) => {
                EndpointTrust::UnknownIssuer
            }
            Some(other) => EndpointTrust::NoAnswer(NoAnswer::Handshake(other.clone())),
            None => EndpointTrust::NoAnswer(NoAnswer::Io(error.kind())),
        },
    }
}

async fn connect_direct(host: &str, port: u16, timeout: Duration) -> Result<TcpStream, NoAnswer> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| NoAnswer::Dns)?
        .collect();
    connect_first_reachable(&addrs, timeout)
        .await
        .map_err(|error| NoAnswer::Connect(error.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;
    use tokio_rustls::rustls::pki_types::pem::PemObject as _;
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};

    /// 5 s bounds each verdict in these tests: a local handshake takes milliseconds.
    const VERDICT_TIMEOUT: Duration = Duration::from_secs(5);

    /// A root no system trusts, and a `localhost` certificate it signs.
    struct PrivateIssuer {
        root_pem: String,
        leaf: CertificateDer<'static>,
        leaf_key: PrivateKeyDer<'static>,
    }

    fn private_issuer() -> PrivateIssuer {
        let mut root = rcgen::CertificateParams::new(vec!["Inspecting Proxy Root".to_string()])
            .expect("root params");
        root.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        root.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::CrlSign,
        ];
        let root_key = rcgen::KeyPair::generate().expect("root key");
        let root_cert = root.self_signed(&root_key).expect("root cert");
        let issuer = rcgen::Issuer::from_params(&root, &root_key);
        let mut leaf =
            rcgen::CertificateParams::new(vec!["localhost".to_string()]).expect("leaf params");
        leaf.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        let leaf_key = rcgen::KeyPair::generate().expect("leaf key");
        let leaf_cert = leaf.signed_by(&leaf_key, &issuer).expect("leaf cert");
        PrivateIssuer {
            root_pem: root_cert.pem(),
            leaf: leaf_cert.der().clone(),
            leaf_key: PrivateKeyDer::from_pem_slice(leaf_key.serialize_pem().as_bytes())
                .expect("leaf key der"),
        }
    }

    /// A TLS listener on loopback presenting `issuer`'s leaf to every client, for as long as the
    /// test runs.
    async fn tls_listener(issuer: &PrivateIssuer) -> u16 {
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("protocol versions")
        .with_no_client_auth()
        .with_single_cert(vec![issuer.leaf.clone()], issuer.leaf_key.clone_key())
        .expect("server config");
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let _ = acceptor.accept(stream).await;
                });
            }
        });
        port
    }

    /// An upstream proxy on loopback that opens every `CONNECT` tunnel it is asked for, and counts
    /// them.
    async fn connect_proxy() -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let tunnels = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&tunnels);
        tokio::spawn(async move {
            while let Ok((mut client, _)) = listener.accept().await {
                let counted = Arc::clone(&counted);
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        if client.read(&mut byte).await.unwrap_or(0) == 0 {
                            return;
                        }
                        head.push(byte[0]);
                    }
                    let head = String::from_utf8_lossy(&head).to_string();
                    let Some(authority) = head.split_whitespace().nth(1) else {
                        return;
                    };
                    let Ok(mut target) =
                        TcpStream::connect(authority.replace("localhost", "127.0.0.1")).await
                    else {
                        return;
                    };
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let _ = client
                        .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                        .await;
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut target).await;
                });
            }
        });
        (port, tunnels)
    }

    fn endpoint(port: u16, exit: Exit) -> TlsEndpoint {
        TlsEndpoint {
            host: "localhost".to_string(),
            port,
            exit,
        }
    }

    #[tokio::test]
    async fn an_issuer_the_roots_lack_is_unknown_and_trusted_once_the_bundle_holds_it() {
        let issuer = private_issuer();
        let port = tls_listener(&issuer).await;
        let direct = endpoint(port, Exit::Direct);

        let system_only = endpoint_trust(&direct, &CaBundle::default(), VERDICT_TIMEOUT).await;
        assert_eq!(system_only, EndpointTrust::UnknownIssuer);

        let bundle = CaBundle::from_pem(issuer.root_pem.as_bytes()).expect("bundle");
        let with_issuer = endpoint_trust(&direct, &bundle, VERDICT_TIMEOUT).await;
        assert_eq!(with_issuer, EndpointTrust::Trusted);
    }

    #[tokio::test]
    async fn the_verdict_goes_through_the_upstream_proxy_when_the_exit_names_one() {
        let issuer = private_issuer();
        let port = tls_listener(&issuer).await;
        let (proxy_port, tunnels) = connect_proxy().await;
        let proxy = UpstreamProxy::parse(&format!("http://127.0.0.1:{proxy_port}")).expect("proxy");
        let through_proxy = endpoint(port, Exit::UpstreamProxy(proxy));

        let verdict = endpoint_trust(&through_proxy, &CaBundle::default(), VERDICT_TIMEOUT).await;
        assert_eq!(verdict, EndpointTrust::UnknownIssuer);
        assert_eq!(tunnels.load(std::sync::atomic::Ordering::SeqCst), 1);

        let refusing = UpstreamProxy::parse("http://127.0.0.1:1").expect("proxy");
        let unreachable = endpoint(port, Exit::UpstreamProxy(refusing));
        let verdict = endpoint_trust(&unreachable, &CaBundle::default(), VERDICT_TIMEOUT).await;
        assert_eq!(
            verdict,
            EndpointTrust::NoAnswer(NoAnswer::UpstreamProxy(UpstreamFailure::Connect))
        );
    }

    #[tokio::test]
    async fn an_endpoint_that_does_not_answer_gives_no_verdict() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);
        let verdict = endpoint_trust(
            &endpoint(port, Exit::Direct),
            &CaBundle::default(),
            VERDICT_TIMEOUT,
        )
        .await;
        assert!(
            matches!(verdict, EndpointTrust::NoAnswer(NoAnswer::Connect(_))),
            "{verdict:?}"
        );
    }

    #[test]
    fn an_upstream_proxy_never_prints_its_credential() {
        let proxy = UpstreamProxy::parse("http://user:hunter2@proxy.corp:3128").expect("proxy");
        let printed = format!("{proxy:?}");
        assert!(!printed.contains("hunter2"), "{printed}");
        assert!(!printed.contains("dXNlcjpodW50ZXIy"), "{printed}");
    }
}
