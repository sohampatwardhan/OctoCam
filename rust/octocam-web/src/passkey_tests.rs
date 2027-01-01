//! Drives the real passkey handlers with a software authenticator.

use super::*;
use ciborium::Value as Cbor;
use ring::{
    digest,
    rand::SystemRandom,
    signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING},
};
use serde_json::{json, Value};

const HOST: &str = "octocam.example.ts.net";
const ORIGIN: &str = "https://octocam.example.ts.net";
const USER_PRESENT: u8 = 0x01;
const ATTESTED_DATA: u8 = 0x40;

struct Device {
    state: Arc<AppState>,
    _dir: tempfile::TempDir,
}

impl Device {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let (motion_tx, _) = tokio::sync::broadcast::channel(1);
        let (mqtt_reload_tx, _) = tokio::sync::broadcast::channel(1);
        let db = db::Database::init(&path("octocam.db")).unwrap();
        db.create_user("owner", "unused", "admin").unwrap();
        let state = Arc::new(AppState {
            config_path: path("settings.json"),
            wifi_cache_path: path("wifi.json"),
            mediamtx_config_path: path("mediamtx.yml"),
            homekit_status_path: path("homekit.json"),
            matter_identity_path: path("matter-identity"),
            matter_env_path: path("matter-env"),
            matter_status_path: path("matter-status"),
            matter_storage_dir: path("matter"),
            db_path: path("octocam.db"),
            db,
            secret_key: "test-secret".to_string(),
            snapshot_cache: Arc::new(tokio::sync::Mutex::new(None)),
            internal_listener_down: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            motion_detected: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            motion_tx,
            motion_health: Arc::new(motion::MotionHealth::default()),
            mqtt_status: Arc::new(std::sync::Mutex::new(mqtt::MqttStatus::default())),
            mqtt_reload_tx,
        });
        Self { state, _dir: dir }
    }

    /// A device whose owner already has `key` registered.
    fn with_passkey(key: &Authenticator) -> Self {
        let device = Self::new();
        device
            .state
            .db
            .add_passkey(1, &key.credential_id, &key.attestation(HOST), "Test", None)
            .unwrap();
        device
    }

    fn headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HOST.parse().unwrap());
        let session = security::sign_session_for_user(&self.state.secret_key, 1, "owner");
        headers.insert(
            header::COOKIE,
            format!("{SESSION_COOKIE}={session}").parse().unwrap(),
        );
        headers
    }

    async fn start_login(&self) -> Value {
        let mut headers = self.headers();
        headers.remove(header::COOKIE);
        let result = api_passkey_login_start(State(self.state.clone()), headers).await;
        body(response(result)).await
    }

    async fn finish_login(&self, payload: Value) -> Response {
        let payload = serde_json::from_value(payload).unwrap();
        response(api_passkey_login_finish(State(self.state.clone()), Json(payload)).await)
    }

    async fn start_registration(&self) -> Value {
        let result = api_passkey_register_start(State(self.state.clone()), self.headers()).await;
        body(response(result)).await
    }

    async fn finish_registration(&self, payload: Value) -> Value {
        let payload = serde_json::from_value(payload).unwrap();
        let result =
            api_passkey_register_finish(State(self.state.clone()), self.headers(), Json(payload))
                .await;
        body(response(result)).await
    }

    fn stored_counter(&self, key: &Authenticator) -> u32 {
        let found = self.state.db.get_passkey_by_credential_id(&key.credential_id);
        found.unwrap().unwrap().counter
    }

    fn passkey_count(&self) -> usize {
        self.state.db.list_passkeys_for_user(1).unwrap().len()
    }
}

fn response(result: AppResult) -> Response {
    match result {
        Ok(response) => response,
        Err(_) => panic!("handler returned an internal error"),
    }
}

async fn body(response: Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn signed_in(response: &Response) -> bool {
    response.headers().contains_key(header::SET_COOKIE)
}

fn b64(bytes: &[u8]) -> String {
    security::encode_base64_url(bytes)
}

struct Authenticator {
    pair: EcdsaKeyPair,
    credential_id: Vec<u8>,
}

/// The parts of an assertion a test may want to get wrong. Everything is
/// signed correctly regardless, so each test isolates exactly one check.
struct Claims<'a> {
    kind: &'a str,
    origin: &'a str,
    rp_id: &'a str,
    flags: u8,
    counter: u32,
}

impl Default for Claims<'_> {
    fn default() -> Self {
        Self { kind: "webauthn.get", origin: ORIGIN, rp_id: HOST, flags: USER_PRESENT, counter: 0 }
    }
}

fn client_data(kind: &str, challenge: &str, origin: &str) -> Vec<u8> {
    json!({ "type": kind, "challenge": challenge, "origin": origin }).to_string().into_bytes()
}

impl Authenticator {
    fn new() -> Self {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
        let pair =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng).unwrap();
        Self { pair, credential_id: security::generate_random_bytes(16) }
    }

    fn attestation(&self, rp_id: &str) -> Vec<u8> {
        let point = self.pair.public_key().as_ref();
        let cose = Cbor::Map(vec![
            (1.into(), 2.into()),
            (3.into(), (-7).into()),
            ((-1).into(), 1.into()),
            ((-2).into(), Cbor::Bytes(point[1..33].to_vec())),
            ((-3).into(), Cbor::Bytes(point[33..65].to_vec())),
        ]);
        let mut auth_data = authenticator_data(rp_id, USER_PRESENT | ATTESTED_DATA, 0);
        auth_data.extend([0; 16]);
        auth_data.extend((self.credential_id.len() as u16).to_be_bytes());
        auth_data.extend(&self.credential_id);
        ciborium::into_writer(&cose, &mut auth_data).unwrap();

        let object = Cbor::Map(vec![
            ("fmt".into(), "none".into()),
            ("attStmt".into(), Cbor::Map(vec![])),
            ("authData".into(), Cbor::Bytes(auth_data)),
        ]);
        let mut out = Vec::new();
        ciborium::into_writer(&object, &mut out).unwrap();
        out
    }

    fn assertion(&self, start: &Value, claims: Claims) -> Value {
        let challenge = start["publicKey"]["challenge"].as_str().unwrap();
        let client_data = client_data(claims.kind, challenge, claims.origin);
        let auth_data = authenticator_data(claims.rp_id, claims.flags, claims.counter);
        let mut signed = auth_data.clone();
        signed.extend(digest::digest(&digest::SHA256, &client_data).as_ref());
        let signature = self.pair.sign(&SystemRandom::new(), &signed).unwrap();
        json!({
            "challenge_id": start["challenge_id"],
            "id": b64(&self.credential_id),
            "response": {
                "clientDataJSON": b64(&client_data),
                "authenticatorData": b64(&auth_data),
                "signature": b64(signature.as_ref()),
                "userHandle": null,
            },
        })
    }

    fn registration(&self, start: &Value) -> Value {
        let challenge = start["publicKey"]["challenge"].as_str().unwrap();
        json!({
            "challenge_id": start["challenge_id"],
            "id": b64(&self.credential_id),
            "name": "Laptop",
            "response": {
                "clientDataJSON": b64(&client_data("webauthn.create", challenge, ORIGIN)),
                "attestationObject": b64(&self.attestation(HOST)),
            },
        })
    }
}

fn authenticator_data(rp_id: &str, flags: u8, counter: u32) -> Vec<u8> {
    let mut data = digest::digest(&digest::SHA256, rp_id.as_bytes()).as_ref().to_vec();
    data.push(flags);
    data.extend(counter.to_be_bytes());
    data
}

async fn login_with(claims: Claims<'_>) -> bool {
    let key = Authenticator::new();
    let device = Device::with_passkey(&key);
    let start = device.start_login().await;
    signed_in(&device.finish_login(key.assertion(&start, claims)).await)
}

#[tokio::test]
async fn knowing_a_credential_id_is_not_enough_to_sign_in() {
    let key = Authenticator::new();
    let device = Device::with_passkey(&key);
    let start = device.start_login().await;
    let forged = json!({
        "challenge_id": start["challenge_id"],
        "id": b64(&key.credential_id),
        "response": {
            "clientDataJSON": "", "authenticatorData": "", "signature": "", "userHandle": null,
        },
    });
    assert!(!signed_in(&device.finish_login(forged).await));
}

#[tokio::test]
async fn login_start_does_not_reveal_credential_ids() {
    let device = Device::with_passkey(&Authenticator::new());
    assert_eq!(device.start_login().await["publicKey"]["allowCredentials"], json!([]));
}

#[tokio::test]
async fn genuine_passkey_signs_in() {
    assert!(login_with(Claims::default()).await);
}

#[tokio::test]
async fn signature_from_another_key_is_rejected() {
    let key = Authenticator::new();
    let device = Device::with_passkey(&key);
    let mut imposter = Authenticator::new();
    imposter.credential_id = key.credential_id.clone();
    let start = device.start_login().await;
    let assertion = imposter.assertion(&start, Claims::default());
    assert!(!signed_in(&device.finish_login(assertion).await));
}

#[tokio::test]
async fn assertion_for_another_challenge_is_rejected() {
    let key = Authenticator::new();
    let device = Device::with_passkey(&key);
    let mut assertion = key.assertion(&device.start_login().await, Claims::default());
    assertion["challenge_id"] = device.start_login().await["challenge_id"].clone();
    assert!(!signed_in(&device.finish_login(assertion).await));
}

#[tokio::test]
async fn assertion_cannot_be_replayed() {
    let key = Authenticator::new();
    let device = Device::with_passkey(&key);
    let assertion = key.assertion(&device.start_login().await, Claims::default());
    assert!(signed_in(&device.finish_login(assertion.clone()).await));
    assert!(!signed_in(&device.finish_login(assertion).await));
}

#[tokio::test]
async fn assertion_from_another_origin_is_rejected() {
    assert!(!login_with(Claims { origin: "https://evil.example", ..Claims::default() }).await);
}

#[tokio::test]
async fn assertion_from_an_insecure_origin_is_rejected() {
    let origin = "http://octocam.example.ts.net";
    assert!(!login_with(Claims { origin, ..Claims::default() }).await);
}

#[tokio::test]
async fn assertion_for_another_relying_party_is_rejected() {
    let claims = Claims { origin: "https://evil.example", rp_id: "evil.example", ..Claims::default() };
    assert!(!login_with(claims).await);
}

#[tokio::test]
async fn registration_client_data_is_not_a_login() {
    assert!(!login_with(Claims { kind: "webauthn.create", ..Claims::default() }).await);
}

#[tokio::test]
async fn assertion_without_user_presence_is_rejected() {
    assert!(!login_with(Claims { flags: 0, ..Claims::default() }).await);
}

#[tokio::test]
async fn stores_the_authenticators_counter_and_rejects_a_rollback() {
    let key = Authenticator::new();
    let device = Device::with_passkey(&key);
    let start = device.start_login().await;
    let first = key.assertion(&start, Claims { counter: 7, ..Claims::default() });
    assert!(signed_in(&device.finish_login(first).await));
    assert_eq!(device.stored_counter(&key), 7);

    let start = device.start_login().await;
    let cloned = key.assertion(&start, Claims { counter: 7, ..Claims::default() });
    assert!(!signed_in(&device.finish_login(cloned).await));
}

#[tokio::test]
async fn registered_passkey_can_sign_in() {
    let key = Authenticator::new();
    let device = Device::new();
    let start = device.start_registration().await;
    let result = device.finish_registration(key.registration(&start)).await;
    assert_eq!(result["success"], true, "{result}");

    let start = device.start_login().await;
    assert!(signed_in(&device.finish_login(key.assertion(&start, Claims::default())).await));
}

#[tokio::test]
async fn registration_for_another_challenge_is_rejected() {
    let key = Authenticator::new();
    let device = Device::new();
    let mut registration = key.registration(&device.start_registration().await);
    registration["challenge_id"] = device.start_registration().await["challenge_id"].clone();
    assert_eq!(device.finish_registration(registration).await["success"], false);
    assert_eq!(device.passkey_count(), 0);
}

#[tokio::test]
async fn registration_must_match_the_attested_credential_id() {
    let device = Device::new();
    let mut registration = Authenticator::new().registration(&device.start_registration().await);
    registration["id"] = json!(b64(b"someone-elses-id"));
    assert_eq!(device.finish_registration(registration).await["success"], false);
    assert_eq!(device.passkey_count(), 0);
}

// Counters used to be incremented server-side on every login, so stored values
// are fiction. Left alone they would lock out real authenticators.
#[test]
fn invented_counters_are_cleared_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.db");
    let id = {
        let db = db::Database::init(&path).unwrap();
        db.create_user("owner", "unused", "admin").unwrap();
        let id = db.add_passkey(1, b"id", b"key", "Old", None).unwrap().id;
        db.update_passkey_counter(id, 5).unwrap();
        id
    };
    rusqlite::Connection::open(&path).unwrap().pragma_update(None, "user_version", 0).unwrap();

    let counter = |db: &db::Database| db.get_passkey_by_credential_id(b"id").unwrap().unwrap().counter;
    let db = db::Database::init(&path).unwrap();
    assert_eq!(counter(&db), 0);

    db.update_passkey_counter(id, 9).unwrap();
    drop(db);
    assert_eq!(counter(&db::Database::init(&path).unwrap()), 9);
}

/// Setup creates an admin and logs the caller in, so it must be a one-time door.
#[tokio::test]
async fn setup_cannot_be_repeated_once_finished() {
    let device = Device::new();
    let done = settings::Settings {
        setup_complete: true,
        ..Default::default()
    };
    settings::save_settings(&device.state.config_path, &done).unwrap();

    let response = attempt_setup(&device).await;

    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(response.headers().get(header::SET_COOKIE).is_none());
    assert!(device.state.db.get_user_by_username("intruder").unwrap().is_none());
}

/// A missing or damaged settings file reads as "setup not finished", but the
/// accounts are still there, so setup must stay closed.
#[tokio::test]
async fn setup_stays_closed_while_accounts_exist() {
    let device = Device::new();

    let response = attempt_setup(&device).await;

    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(response.headers().get(header::SET_COOKIE).is_none());
    assert!(device.state.db.get_user_by_username("intruder").unwrap().is_none());
}

async fn attempt_setup(device: &Device) -> Response {
    let body = json!({
        "admin_username": "intruder",
        "admin_password": "pw",
        "admin_password_confirm": "pw",
    });
    let Value::Object(body) = body else { unreachable!() };
    api_setup_post(State(device.state.clone()), Json(body)).await
}

#[tokio::test]
async fn failed_first_setup_can_be_tried_again() {
    let device = Device::new();
    device.state.db.delete_user(1).unwrap();
    // A folder where the settings file belongs makes saving fail.
    std::fs::create_dir(&device.state.config_path).unwrap();

    let response = attempt_setup(&device).await;

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(response.headers().get(header::SET_COOKIE).is_none());
    assert!(!device.state.db.has_users().unwrap());
}
