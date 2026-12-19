use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::crypto::{self, WebPkiSupportedAlgorithms, aws_lc_rs};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{
    ClientConfig, DigitallySignedStruct, Error as TlsError, SignatureScheme,
};
use tokio_rustls::{TlsConnector, client::TlsStream as ClientTlsStream};
use tokio_util::either::Either;
use tracing::{debug, info};

use super::Credentials;
use crate::rfb::VncError;

#[derive(Debug)]
struct PeerSignature(WebPkiSupportedAlgorithms);

impl ServerCertVerifier for PeerSignature {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer,
        _intermediates: &[CertificateDer],
        _server_name: &ServerName,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        crypto::verify_tls12_signature(message, cert, signature, &self.0)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        crypto::verify_tls13_signature(message, cert, signature, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
enum VeNCryptSubtype {
    Plain = 256,
    TlsNone = 257,
    TlsPlain = 259,
    X509None = 260,
    X509Plain = 262,
}

impl VeNCryptSubtype {
    async fn negotiate<S>(stream: &mut S) -> Result<Self, VncError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        const PREFERRED: [VeNCryptSubtype; 5] = [
            VeNCryptSubtype::X509Plain,
            VeNCryptSubtype::TlsPlain,
            VeNCryptSubtype::Plain,
            VeNCryptSubtype::X509None,
            VeNCryptSubtype::TlsNone,
        ];
        let count = usize::from(stream.read_u8().await?);
        let mut buffer = [[0; 4]; u8::MAX as usize];
        let offered = &mut buffer[..count];
        stream.read_exact(offered.as_flattened_mut()).await?;
        let subtype = PREFERRED
            .into_iter()
            .find(|&kind| offered.contains(&(kind as u32).to_be_bytes()))
            .ok_or_else(|| VncError::General("No compatible VeNCrypt subtype".into()))?;
        info!(?subtype, "Selected VeNCrypt subtype");
        stream.write_u32(subtype as u32).await?;
        if stream.read_u8().await? != 1 {
            return Err(VncError::General(
                "Server rejected VeNCrypt subtype selection".into(),
            ));
        }
        Ok(subtype)
    }
}

pub(super) type VncStream<S> = Either<S, Box<ClientTlsStream<S>>>;

impl Credentials {
    pub(super) async fn vencrypt<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        mut stream: S,
        server_name: &str,
    ) -> Result<VncStream<S>, VncError> {
        use VeNCryptSubtype::{Plain, TlsNone, TlsPlain, X509None, X509Plain};

        Self::negotiate_version(&mut stream).await?;
        let subtype = VeNCryptSubtype::negotiate(&mut stream).await?;
        let mut stream = match subtype {
            Plain => Either::Left(stream),
            TlsNone | TlsPlain | X509None | X509Plain => Self::tls(stream, server_name).await?,
        };
        if matches!(subtype, Plain | TlsPlain | X509Plain) {
            self.write_plain(&mut stream).await?;
        }
        Ok(stream)
    }

    async fn negotiate_version<S: AsyncRead + AsyncWrite + Unpin>(
        stream: &mut S,
    ) -> Result<(), VncError> {
        let mut version = [0; 2];
        stream.read_exact(&mut version).await?;
        let [major, minor] = version;
        debug!(major, minor, "Server VeNCrypt version");
        if major != 0 || minor < 2 {
            let reason = format!("Unsupported VeNCrypt version {major}.{minor}");
            return Err(VncError::General(reason));
        }
        stream.write_all(&[0, 2]).await?;
        if stream.read_u8().await? != 0 {
            return Err(VncError::General(
                "Server rejected VeNCrypt version negotiation".into(),
            ));
        }
        Ok(())
    }

    async fn tls<S: AsyncRead + AsyncWrite + Unpin>(
        stream: S,
        server_name: &str,
    ) -> Result<VncStream<S>, VncError> {
        let provider = Arc::new(aws_lc_rs::default_provider());
        let verifier = PeerSignature(provider.signature_verification_algorithms);
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(std::io::Error::other)?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(config));
        let server_name = ServerName::try_from(server_name.to_owned())
            .map_err(|error| VncError::General(format!("Invalid server name: {error}")))?;
        let stream = connector
            .connect(server_name, stream)
            .await
            .map_err(|error| VncError::General(format!("TLS handshake failed: {error}")))?;
        Ok(Either::Right(Box::new(stream)))
    }
}
