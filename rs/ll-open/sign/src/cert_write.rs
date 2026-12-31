//! Writes the bytes of an Interlace end-entity certificate for a caller that
//! holds the signing key elsewhere, such as a Web Crypto key that cannot be
//! exported (cloister's ask 6). [`tbs_certificate`] gives the bytes to sign
//! and [`certificate`] puts the signature on them. No key passes through
//! either, and neither checks the signature: [`crate::cert_chain`] does, and
//! reads back what these write.

use const_oid::ObjectIdentifier;
use der::{
    Decode, Encode,
    asn1::{BitString, GeneralizedTime, OctetString, UtcTime, Utf8StringRef},
};
use std::time::Duration;
use x509_cert::{
    Certificate,
    certificate::TbsCertificate,
    ext::Extension,
    name::Name,
    serial_number::SerialNumber,
    spki::{AlgorithmIdentifierOwned, SubjectPublicKeyInfo},
    time::{Time, Validity},
};

use crate::cert_chain::oid_interlace;
use crate::oid::ID_ED25519;

/// What an Interlace certificate states.
#[derive(Debug, Clone, Copy)]
pub struct CertificateFields<'a> {
    /// The Ed25519 public key the certificate names.
    pub subject_key: &'a [u8; 32],
    /// A positive integer, big-endian, of at most 20 octets as DER writes it
    /// (RFC 5280 §4.1.2.2). Unique among its issuer's certificates.
    pub serial: &'a [u8],
    /// Unix seconds: the first and the last second the certificate is valid.
    pub not_before: i64,
    pub not_after: i64,
    pub epoch: Option<u32>,
    pub peer_fp: Option<&'a str>,
    pub scope: Option<&'a str>,
    /// BLAKE3-256 of the canonical confinement document.
    pub confinement_digest: Option<&'a [u8; 32]>,
}

#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    #[error("the serial is zero")]
    ZeroSerial,
    #[error("the certificate is valid until before it is valid")]
    EmptyValidity,
    #[error("Unix second {0} is before 1970 or after 9999")]
    Time(i64),
    #[error("these bytes are not a DER TBSCertificate to be signed with Ed25519")]
    NotTbs,
    #[error("the certificate cannot be written: {0}")]
    Der(der::Error),
}

// Written out because `der` built without `std` has no `Error` impl for
// `#[from]` to name as the source.
impl From<der::Error> for WriteError {
    fn from(error: der::Error) -> Self {
        Self::Der(error)
    }
}

/// One extension: (OID, critical, extnValue contents).
pub(crate) type RawExtension = (ObjectIdentifier, bool, Vec<u8>);

/// The DER of the TBSCertificate that states `fields`: X.509 v3, an empty
/// issuer and subject, and the Interlace extensions there are, none critical,
/// in the order epoch, peer fingerprint, scope, confinement digest.
pub fn tbs_certificate(fields: &CertificateFields<'_>) -> Result<Vec<u8>, WriteError> {
    let nobody = Name::default();
    let extensions = interlace_extensions(
        fields.epoch,
        fields.peer_fp,
        fields.scope,
        fields.confinement_digest,
    )?;
    let validity = (fields.not_before, fields.not_after);
    let tbs = tbs(
        fields.subject_key,
        fields.serial,
        (&nobody, &nobody),
        validity,
        extensions,
    )?;
    Ok(tbs.to_der()?)
}

/// The DER of the certificate whose TBSCertificate is `tbs` and whose issuer
/// signed exactly those bytes with `signature`.
pub fn certificate(tbs: &[u8], signature: &[u8; 64]) -> Result<Vec<u8>, WriteError> {
    let tbs_certificate = TbsCertificate::from_der(tbs).map_err(|_| WriteError::NotTbs)?;
    // The signature is over `tbs`, so that is what the certificate must hold.
    if tbs_certificate.signature != ed25519() || tbs_certificate.to_der()? != tbs {
        return Err(WriteError::NotTbs);
    }
    let certificate = Certificate {
        tbs_certificate,
        signature_algorithm: ed25519(),
        signature: BitString::from_bytes(signature)?,
    };
    Ok(certificate.to_der()?)
}

fn ed25519() -> AlgorithmIdentifierOwned {
    AlgorithmIdentifierOwned {
        oid: ID_ED25519,
        parameters: None,
    }
}

pub(crate) fn tbs(
    subject_key: &[u8; 32],
    serial: &[u8],
    (issuer, subject): (&Name, &Name),
    (not_before, not_after): (i64, i64),
    extensions: Vec<RawExtension>,
) -> Result<TbsCertificate, WriteError> {
    if serial.iter().all(|octet| *octet == 0) {
        return Err(WriteError::ZeroSerial);
    }
    if not_after < not_before {
        return Err(WriteError::EmptyValidity);
    }
    let extensions = extensions
        .into_iter()
        .map(|(extn_id, critical, value)| {
            Ok(Extension {
                extn_id,
                critical,
                extn_value: OctetString::new(value)?,
            })
        })
        .collect::<Result<Vec<_>, der::Error>>()?;
    Ok(TbsCertificate {
        version: x509_cert::Version::V3,
        serial_number: SerialNumber::new(serial)?,
        signature: ed25519(),
        issuer: issuer.clone(),
        validity: Validity {
            not_before: time(not_before)?,
            not_after: time(not_after)?,
        },
        subject: subject.clone(),
        subject_public_key_info: SubjectPublicKeyInfo {
            algorithm: ed25519(),
            subject_public_key: BitString::from_bytes(subject_key)?,
        },
        issuer_unique_id: None,
        subject_unique_id: None,
        extensions: (!extensions.is_empty()).then_some(extensions),
    })
}

/// UTCTime through 2049 and GeneralizedTime from 2050 (RFC 5280 §4.1.2.5).
fn time(seconds: i64) -> Result<Time, WriteError> {
    let refused = || WriteError::Time(seconds);
    let since = Duration::from_secs(u64::try_from(seconds).map_err(|_| refused())?);
    if let Ok(utc) = UtcTime::from_unix_duration(since) {
        return Ok(Time::UtcTime(utc));
    }
    GeneralizedTime::from_unix_duration(since)
        .map(Time::GeneralTime)
        .map_err(|_| refused())
}

pub(crate) fn interlace_extensions(
    epoch: Option<u32>,
    peer_fp: Option<&str>,
    scope: Option<&str>,
    confinement_digest: Option<&[u8; 32]>,
) -> Result<Vec<RawExtension>, der::Error> {
    let mut extensions = Vec::new();
    let mut add = |oid, value| extensions.push((oid, false, value));
    if let Some(epoch) = epoch {
        add(oid_interlace::EPOCH, epoch.to_der()?);
    }
    if let Some(peer_fp) = peer_fp {
        add(
            oid_interlace::PEER_FP,
            Utf8StringRef::new(peer_fp)?.to_der()?,
        );
    }
    if let Some(scope) = scope {
        add(oid_interlace::SCOPE, Utf8StringRef::new(scope)?.to_der()?);
    }
    if let Some(digest) = confinement_digest {
        let digest = OctetString::new(digest.as_slice())?;
        add(oid_interlace::CONFINEMENT_DIGEST, digest.to_der()?);
    }
    Ok(extensions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cert_chain::{CertClaims, CertProfile, verify_cert_chain};
    use ed25519_dalek::{Signer, SigningKey};

    /// 2049-12-31T23:59:59Z, the last second UTCTime writes.
    const LAST_UTC: i64 = 2_524_607_999;
    /// 9999-12-31T23:59:59Z, the last GeneralizedTime writes.
    const LAST: i64 = 253_402_300_799;

    fn fields(subject_key: &[u8; 32]) -> CertificateFields<'_> {
        CertificateFields {
            subject_key,
            serial: &[1],
            not_before: 1_700_000_000,
            not_after: 1_700_000_300,
            epoch: None,
            peer_fp: None,
            scope: None,
            confinement_digest: None,
        }
    }

    fn read_back(fields: &CertificateFields<'_>) -> CertClaims {
        let master = SigningKey::from_bytes(&[7; 32]);
        let tbs = tbs_certificate(fields).unwrap();
        let der = certificate(&tbs, &master.sign(&tbs).to_bytes()).unwrap();
        verify_cert_chain(&der, master.verifying_key().as_bytes()).unwrap()
    }

    #[test]
    fn each_claim_reads_back_as_written() {
        let key = *SigningKey::from_bytes(&[8; 32]).verifying_key().as_bytes();
        let bare = read_back(&fields(&key));
        assert_eq!(bare.ephemeral_pubkey, key);
        assert_eq!(
            (bare.not_before, bare.not_after),
            (1_700_000_000, 1_700_000_300)
        );
        assert_eq!(bare.profile, CertProfile::Interlace);
        assert_eq!((bare.epoch, bare.peer_fp, bare.scope), (None, None, None));
        assert_eq!(bare.confinement_digest, None);

        let digest = [0xD1; 32];
        for epoch in [0, 127, 128, u32::MAX] {
            let full = read_back(&CertificateFields {
                epoch: Some(epoch),
                peer_fp: Some("sha256:péer"),
                scope: Some(""),
                confinement_digest: Some(&digest),
                ..fields(&key)
            });
            assert_eq!(full.epoch, Some(epoch));
            assert_eq!(full.peer_fp.as_deref(), Some("sha256:péer"));
            assert_eq!(full.scope.as_deref(), Some(""));
            assert_eq!(full.confinement_digest, Some(digest));
        }
    }

    #[test]
    fn a_time_takes_the_form_its_year_has() {
        let key = *SigningKey::from_bytes(&[8; 32]).verifying_key().as_bytes();
        let window = |not_before, not_after| CertificateFields {
            not_before,
            not_after,
            ..fields(&key)
        };
        let across = window(LAST_UTC, LAST_UTC + 1);
        let tbs = tbs_certificate(&across).unwrap();
        let written = b"\x17\x0d491231235959Z\x18\x0f20500101000000Z";
        assert!(tbs.windows(written.len()).any(|at| at == written));
        for (not_before, not_after) in [(LAST_UTC, LAST_UTC + 1), (0, 0), (LAST, LAST)] {
            let claims = read_back(&window(not_before, not_after));
            assert_eq!(
                (claims.not_before, claims.not_after),
                (not_before, not_after)
            );
        }

        for second in [-1, LAST + 1, i64::MIN, i64::MAX] {
            let refused = tbs_certificate(&window(second, second));
            assert!(matches!(refused, Err(WriteError::Time(s)) if s == second));
        }
        let refused = tbs_certificate(&window(1, 0));
        assert!(matches!(refused, Err(WriteError::EmptyValidity)));
    }

    #[test]
    fn a_serial_is_positive_and_fits_twenty_octets() {
        let key = [8; 32];
        let with = |serial| {
            tbs_certificate(&CertificateFields {
                serial,
                ..fields(&key)
            })
        };
        let first = with(&[1]).unwrap();
        assert_eq!(with(&[0, 0, 1]).unwrap(), first);
        assert_ne!(with(&[2]).unwrap(), first);
        assert!(with(&[0x7F; 20]).is_ok());
        assert!(matches!(with(&[]), Err(WriteError::ZeroSerial)));
        assert!(matches!(with(&[0, 0]), Err(WriteError::ZeroSerial)));
        assert!(matches!(with(&[0x80; 20]), Err(WriteError::Der(_))));
        assert!(matches!(with(&[1; 21]), Err(WriteError::Der(_))));
    }

    #[test]
    fn only_the_bytes_that_were_signed_become_a_certificate() {
        let key = [8; 32];
        let good = tbs_certificate(&fields(&key)).unwrap();
        assert!(certificate(&good, &[0; 64]).is_ok());
        let refused = |tbs: &[u8]| matches!(certificate(tbs, &[0; 64]), Err(WriteError::NotTbs));
        assert!(refused(&[]));
        assert!(refused(&good[1..]));
        let mut longer = good.clone();
        longer.push(0);
        assert!(refused(&longer));
        // The first of the two Ed25519 identifiers is the signature's; .113
        // is Ed448's.
        let at = good.windows(3).position(|at| at == [0x2B, 0x65, 0x70]);
        let mut other = good.clone();
        other[at.unwrap() + 2] = 0x71;
        assert!(refused(&other));
    }
}
