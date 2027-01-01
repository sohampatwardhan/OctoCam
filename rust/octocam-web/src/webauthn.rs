//! Verification of passkey (WebAuthn) registrations and sign-ins.
//!
//! The relying party ID is taken from the signed-in page's origin and checked
//! against the hash the authenticator signed, never from a request header. At
//! sign-in it must also equal the one the passkey was registered for.

use crate::security::decode_base64_url;
use ciborium::Value as Cbor;
use constant_time_eq::constant_time_eq;
use http::Uri;
use ring::signature::{
    RsaPublicKeyComponents, UnparsedPublicKey, ECDSA_P256_SHA256_ASN1, RSA_PKCS1_2048_8192_SHA256,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};

const USER_PRESENT: u8 = 0x01;
const ATTESTED_DATA: u8 = 0x40;
/// RP ID hash (32), flags (1), signature counter (4).
const HEADER_LEN: usize = 37;
const AAGUID_LEN: usize = 16;

type Verified<T> = Result<T, &'static str>;

#[derive(Deserialize)]
struct ClientData {
    #[serde(rename = "type")]
    kind: String,
    challenge: String,
    origin: String,
}

struct AuthData<'a> {
    rp_id_hash: &'a [u8],
    flags: u8,
    counter: u32,
    rest: &'a [u8],
}

struct Attested {
    rp_id_hash: Vec<u8>,
    credential_id: Vec<u8>,
    key: PublicKey,
}

enum PublicKey {
    /// Uncompressed SEC1 point.
    Es256(Vec<u8>),
    Rs256 { n: Vec<u8>, e: Vec<u8> },
}

pub struct Assertion<'a> {
    pub client_data: &'a [u8],
    pub auth_data: &'a [u8],
    pub signature: &'a [u8],
}

/// Checks a new passkey before it is stored. The attestation statement is not
/// evaluated: we ask for none, so the authenticator's make is not proven.
pub fn verify_registration(
    challenge: &[u8],
    credential_id: &[u8],
    client_data: &[u8],
    attestation_object: &[u8],
) -> Verified<()> {
    let attested = parse_attestation(attestation_object)?;
    let rp_id_hash = verify_client_data(client_data, "webauthn.create", challenge)?;
    if attested.rp_id_hash != rp_id_hash {
        return Err("Passkey belongs to a different address");
    }
    if attested.credential_id != credential_id {
        return Err("Passkey ID mismatch");
    }
    Ok(())
}

/// Checks a sign-in against the attestation object stored at registration and
/// returns the authenticator's signature counter, to be stored.
pub fn verify_assertion(
    challenge: &[u8],
    stored_attestation: &[u8],
    stored_counter: u32,
    assertion: &Assertion,
) -> Verified<u32> {
    let registered = parse_attestation(stored_attestation)?;
    let origin_hash = verify_client_data(assertion.client_data, "webauthn.get", challenge)?;
    let auth = parse_auth_data(assertion.auth_data)?;
    if auth.rp_id_hash != origin_hash || auth.rp_id_hash != registered.rp_id_hash {
        return Err("Passkey belongs to a different address");
    }

    let mut signed = assertion.auth_data.to_vec();
    signed.extend(Sha256::digest(assertion.client_data));
    registered.key.verify(&signed, assertion.signature)?;

    // Zero on both sides means the authenticator keeps no counter (synced
    // passkeys). Otherwise a counter that fails to advance suggests a clone.
    if (auth.counter != 0 || stored_counter != 0) && auth.counter <= stored_counter {
        return Err("Passkey counter did not advance");
    }
    Ok(auth.counter)
}

/// Returns the SHA-256 of the origin's host, which is the expected RP ID hash.
fn verify_client_data(raw: &[u8], kind: &str, challenge: &[u8]) -> Verified<Vec<u8>> {
    let data: ClientData = serde_json::from_slice(raw).map_err(|_| "Malformed client data")?;
    if data.kind != kind {
        return Err("Wrong passkey operation");
    }
    let answered = decode_base64_url(&data.challenge).map_err(|_| "Malformed challenge")?;
    if !constant_time_eq(&answered, challenge) {
        return Err("Challenge mismatch");
    }
    let origin: Uri = data.origin.parse().map_err(|_| "Malformed origin")?;
    let host = origin.host().ok_or("Malformed origin")?;
    if origin.scheme_str() != Some("https") && host != "localhost" {
        return Err("Passkeys need a secure address");
    }
    Ok(Sha256::digest(host.as_bytes()).to_vec())
}

fn parse_auth_data(raw: &[u8]) -> Verified<AuthData<'_>> {
    if raw.len() < HEADER_LEN {
        return Err("Malformed authenticator data");
    }
    let flags = raw[32];
    if flags & USER_PRESENT == 0 {
        return Err("Passkey use was not confirmed");
    }
    Ok(AuthData {
        rp_id_hash: &raw[..32],
        flags,
        counter: u32::from_be_bytes([raw[33], raw[34], raw[35], raw[36]]),
        rest: &raw[HEADER_LEN..],
    })
}

fn parse_attestation(raw: &[u8]) -> Verified<Attested> {
    const MALFORMED: &str = "Malformed passkey";
    let object: Cbor = ciborium::from_reader(raw).map_err(|_| MALFORMED)?;
    let auth_data = object
        .as_map()
        .and_then(|map| map.iter().find(|(key, _)| key.as_text() == Some("authData")))
        .and_then(|(_, value)| value.as_bytes())
        .ok_or(MALFORMED)?;
    let auth = parse_auth_data(auth_data)?;
    if auth.flags & ATTESTED_DATA == 0 {
        return Err(MALFORMED);
    }
    let rest = auth.rest.get(AAGUID_LEN..).ok_or(MALFORMED)?;
    let (len, rest) = rest.split_first_chunk::<2>().ok_or(MALFORMED)?;
    let id_len = usize::from(u16::from_be_bytes(*len));
    let credential_id = rest.get(..id_len).ok_or(MALFORMED)?;
    // Extension data may follow the key; the reader stops after one value.
    let key: Cbor = ciborium::from_reader(&rest[id_len..]).map_err(|_| MALFORMED)?;
    Ok(Attested {
        rp_id_hash: auth.rp_id_hash.to_vec(),
        credential_id: credential_id.to_vec(),
        key: PublicKey::from_cose(&key)?,
    })
}

impl PublicKey {
    /// Accepts the two algorithms registration offers: ES256 and RS256.
    fn from_cose(cose: &Cbor) -> Verified<Self> {
        const UNSUPPORTED: &str = "Unsupported passkey type";
        let map = cose.as_map().ok_or(UNSUPPORTED)?;
        let field = |label: i64| {
            map.iter().find(|(key, _)| *key == Cbor::from(label)).map(|(_, value)| value)
        };
        let int = |label| field(label).and_then(Cbor::as_integer).map(i128::from);
        let bytes = |label| field(label).and_then(Cbor::as_bytes).ok_or(UNSUPPORTED);

        match (int(1), int(3)) {
            (Some(2), Some(-7)) if int(-1) == Some(1) => {
                let (x, y) = (bytes(-2)?, bytes(-3)?);
                if x.len() != 32 || y.len() != 32 {
                    return Err(UNSUPPORTED);
                }
                Ok(Self::Es256([&[0x04], x.as_slice(), y.as_slice()].concat()))
            }
            (Some(3), Some(-257)) => Ok(Self::Rs256 { n: bytes(-1)?.clone(), e: bytes(-2)?.clone() }),
            _ => Err(UNSUPPORTED),
        }
    }

    fn verify(&self, message: &[u8], signature: &[u8]) -> Verified<()> {
        match self {
            Self::Es256(point) => {
                UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, point).verify(message, signature)
            }
            Self::Rs256 { n, e } => RsaPublicKeyComponents { n, e }.verify(
                &RSA_PKCS1_2048_8192_SHA256,
                message,
                signature,
            ),
        }
        .map_err(|_| "Passkey signature is not valid")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Windows Hello can register RSA keys. Made with `openssl dgst -sha256 -sign`.
    #[test]
    fn verifies_rs256_signatures() {
        let n = decode_base64_url("pWXVzPwKeCDxbRCxmGb2HEPEHm_sXqSn5AuTny7u2FNyT9YNhWQXFA3hi2I-sHk6UiqV0cE7eXsNSSnSR4Cu3uQGyc1fa-BbKJzJuehICqbZZ66YnW8zXonAb20jXgnkLI1nFKlyfb88xgFhBMC8wcd5J9gUYEj2QSlf3tCpzdWdMeo1pMhtVFoFlrlkomVY_4gFsW2VcZBsZJcWUcHNIjM-mmE_jmviTCONjnrdSwNw3hw9dF5A8M5kzE8ZU7UCe08kQdWvqDjiqBQIz8USjE3Ol0V64dEwkUNlJVuhK1viek8DqxRGkUiLDXJSYjkWtlIqzeq2GNeJSIiDjW6KGQ").unwrap();
        let signature = decode_base64_url("ez1mRhtyQRSH7r85ffNIYk0cd9_YXHoFIaEpNLQXTP8WVVNeB4SHaoXNoKhGn41R4fsKkQsvYwOs1CtdbCXGh2xiyc4ZmNuhRUNj1iOd2Y-q_Irj9l0ZHql6VbDLXXCZvABtDzbL3K5ZzxKF_5UuqUblQvbCmZKoxcurGz0xP-VW4xZfb4LPeyM8aKTEl3GIylCZpJNU74dV4hV8raB9Swze6qg1AXgsGx1gRXQitMIsQyKbJB4yyMCYkGCDuXhDY1kZhVb8mO7-tcZBR59tgwbWOHhbQpuJmfmcdyVF-mIop1V5agNXIukpdi-topRuIyXP0LdVsA5SyuL-A-qvJA").unwrap();
        let cose = Cbor::Map(vec![
            (1.into(), 3.into()),
            (3.into(), (-257).into()),
            ((-1).into(), Cbor::Bytes(n)),
            ((-2).into(), Cbor::Bytes(vec![1, 0, 1])),
        ]);
        let key = PublicKey::from_cose(&cose).unwrap_or_else(|error| panic!("{error}"));
        assert!(key.verify(b"octocam", &signature).is_ok());
        assert!(key.verify(b"tampered", &signature).is_err());
    }

    #[test]
    fn truncated_input_is_an_error_not_a_panic() {
        for len in 0..HEADER_LEN + 20 {
            let auth_data = vec![0xff; len];
            let object = Cbor::Map(vec![("authData".into(), Cbor::Bytes(auth_data))]);
            let mut raw = Vec::new();
            ciborium::into_writer(&object, &mut raw).unwrap();
            assert!(parse_attestation(&raw).is_err());
        }
    }
}
