//! The fleet CA signs a scoped leaf for the already authorized CONNECT host.
//! Upstream TLS uses the system trust store with normal hostname verification.

use openssl::{
    asn1::Asn1Time,
    bn::{BigNum, MsbOption},
    ec::{EcGroup, EcKey},
    error::ErrorStack,
    hash::MessageDigest,
    nid::Nid,
    pkey::{PKey, Private},
    rsa::Rsa,
    ssl::{SslAcceptor, SslConnector, SslMethod, SslVerifyMode, SslVersion},
    x509::{
        extension::{BasicConstraints, ExtendedKeyUsage, KeyUsage, SubjectAlternativeName},
        X509NameBuilder, X509,
    },
};
use std::collections::HashMap;
use std::io;
use std::net::IpAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_CERTIFICATES: usize = 128;
const CERT_REFRESH: Duration = Duration::from_secs(60 * 60);
const GUEST_CLOCK_SKEW: i64 = 5 * 60;

fn now() -> io::Result<i64> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?;
    i64::try_from(elapsed.as_secs()).map_err(io::Error::other)
}

fn validity(cert: &mut openssl::x509::X509Builder, unix: i64, days: i64) -> Result<(), ErrorStack> {
    let before = Asn1Time::from_unix(unix - GUEST_CLOCK_SKEW)?;
    let after = Asn1Time::from_unix(unix + days * 86400 - GUEST_CLOCK_SKEW)?;
    cert.set_not_before(&before)?;
    cert.set_not_after(&after)
}

pub(crate) fn make_root(common_name: &str) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let key = PKey::from_rsa(Rsa::generate(2048)?)?;
    let mut ca = X509::builder()?;
    let mut name = X509NameBuilder::new()?;
    name.append_entry_by_text("CN", common_name)?;
    let name = name.build();
    let mut serial = BigNum::new()?;
    serial.rand(128, MsbOption::ONE, false)?;
    ca.set_version(2)?;
    let serial = serial.to_asn1_integer()?;
    ca.set_serial_number(&serial)?;
    ca.set_subject_name(&name)?;
    ca.set_issuer_name(&name)?;
    ca.set_pubkey(&key)?;
    validity(&mut ca, now()?, crate::egress::CA_DAYS)?;
    ca.append_extension(BasicConstraints::new().critical().ca().pathlen(0).build()?)?;
    ca.append_extension(
        KeyUsage::new()
            .critical()
            .key_cert_sign()
            .crl_sign()
            .build()?,
    )?;
    ca.sign(&key, MessageDigest::sha256())?;
    Ok((key.private_key_to_pem_pkcs8()?, ca.build().to_pem()?))
}

pub(crate) struct FleetCa {
    cert: X509,
    key: PKey<Private>,
    leaf_key: PKey<Private>,
    issued: Mutex<HashMap<String, (Arc<SslAcceptor>, Instant)>>,
}

impl FleetCa {
    pub fn open(confdir: &Path) -> io::Result<Self> {
        let combined = std::fs::read(confdir.join(crate::egress::CA_COMBINED))?;
        let trust = std::fs::read(confdir.join(crate::egress::CA_CERT))?;
        let cert = X509::from_pem(&trust)?;
        let key = PKey::private_key_from_pem(&combined)?;
        if !cert.public_key()?.public_eq(&key) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "fleet CA certificate and key do not match",
            ));
        }
        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)?;
        let leaf_key = PKey::from_ec_key(EcKey::generate(&group)?)?;
        Ok(Self {
            cert,
            key,
            leaf_key,
            issued: Mutex::new(HashMap::new()),
        })
    }

    pub fn server(&self, host: &str) -> io::Result<Arc<SslAcceptor>> {
        let mut issued = self.issued.lock().unwrap();
        if let Some((acceptor, since)) = issued.get(host) {
            if since.elapsed() < CERT_REFRESH {
                return Ok(acceptor.clone());
            }
        }
        let acceptor = Arc::new(self.make_leaf(host, now()?)?);
        if issued.len() >= MAX_CERTIFICATES {
            if let Some(old) = issued.keys().next().cloned() {
                issued.remove(&old);
            }
        }
        issued.insert(host.to_owned(), (acceptor.clone(), Instant::now()));
        Ok(acceptor)
    }

    fn make_leaf(&self, host: &str, unix: i64) -> Result<SslAcceptor, ErrorStack> {
        let mut leaf = X509::builder()?;
        leaf.set_version(2)?;
        let mut serial = BigNum::new()?;
        serial.rand(128, MsbOption::ONE, false)?;
        let serial = serial.to_asn1_integer()?;
        leaf.set_serial_number(&serial)?;
        let mut subject = X509NameBuilder::new()?;
        subject.append_entry_by_text(
            "CN",
            if host.len() <= 64 {
                host
            } else {
                "Multiplet egress"
            },
        )?;
        let subject = subject.build();
        leaf.set_subject_name(&subject)?;
        leaf.set_issuer_name(self.cert.subject_name())?;
        leaf.set_pubkey(&self.leaf_key)?;
        validity(&mut leaf, unix, 7)?;
        leaf.append_extension(BasicConstraints::new().critical().build()?)?;
        leaf.append_extension(KeyUsage::new().critical().digital_signature().build()?)?;
        leaf.append_extension(ExtendedKeyUsage::new().server_auth().build()?)?;
        let mut names = SubjectAlternativeName::new();
        if host.parse::<IpAddr>().is_ok() {
            names.ip(host);
        } else {
            names.dns(host);
        }
        let names = names.build(&leaf.x509v3_context(Some(&self.cert), None))?;
        leaf.append_extension(names)?;
        leaf.sign(&self.key, MessageDigest::sha256())?;
        let mut server = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls_server())?;
        server.set_min_proto_version(Some(SslVersion::TLS1_2))?;
        server.set_private_key(&self.leaf_key)?;
        server.set_certificate(&leaf.build())?;
        server.check_private_key()?;
        Ok(server.build())
    }
}

pub(crate) fn upstream() -> Result<SslConnector, ErrorStack> {
    let mut client = SslConnector::builder(SslMethod::tls_client())?;
    client.set_verify(SslVerifyMode::PEER);
    client.set_min_proto_version(Some(SslVersion::TLS1_2))?;
    // Send HTTP/1.1 ALPN explicitly so the origin and the forwarded frames agree.
    client.set_alpn_protos(b"\x08http/1.1")?;
    Ok(client.build())
}

#[cfg(test)]
mod tests {
    use super::*;
    use openssl::{
        stack::Stack, x509::store::X509StoreBuilder, x509::verify::X509VerifyParam,
        x509::X509StoreContext,
    };

    #[test]
    fn a_fresh_guest_clock_can_verify_a_fresh_leaf_and_root() {
        let tmp = tempfile::tempdir().unwrap();
        let issued = now().unwrap();
        let (mut key, cert) = make_root("Multiplet Fleet CA").unwrap();
        std::fs::write(tmp.path().join(crate::egress::CA_CERT), &cert).unwrap();
        key.extend_from_slice(&cert);
        std::fs::write(tmp.path().join(crate::egress::CA_COMBINED), key).unwrap();
        let ca = FleetCa::open(tmp.path()).unwrap();
        let tls = ca.server("example.test").unwrap();
        let chain = Stack::new().unwrap();
        let mut store = X509StoreBuilder::new().unwrap();
        store.add_cert(ca.cert).unwrap();
        let mut params = X509VerifyParam::new().unwrap();
        params.set_time(issued - 30);
        params.set_host("example.test").unwrap();
        store.set_param(&params).unwrap();
        let verified = X509StoreContext::new()
            .unwrap()
            .init(
                &store.build(),
                tls.context().certificate().unwrap(),
                &chain,
                |ctx| ctx.verify_cert(),
            )
            .unwrap();
        assert!(verified);
    }
}
