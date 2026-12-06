use std::{
    net::SocketAddr,
    path::Path,
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::Request,
    routing::get,
    serve::Listener,
};
use jsonwebtoken::{EncodingKey, Header, encode};
use serde_json::{Value, json};
use tower::ServiceExt;

use super::*;
use crate::{App, certificates::Certificates, config::Environment, router, tls::TlsListener};

const DOMAIN: &str = "tenant.castvane.test";
const ISSUER: &str = "https://tenant.castvane.test/";
const AUDIENCE: &str = "https://core.castvane.test/";
const PASSWORD: &str = "local-auth0-fixture-password";

fn openssl(args: &[&str], file: &Path) -> Vec<u8> {
    let output = Command::new("openssl")
        .args(args)
        .arg(file)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

async fn request(
    app: &Router,
    method: &str,
    path: &str,
    body: Value,
    token: Option<&str>,
) -> (u16, Value) {
    static CLIENT: AtomicUsize = AtomicUsize::new(1);
    let ip = CLIENT.fetch_add(1, Ordering::Relaxed);
    let peer = SocketAddr::from(([127, 0, 0, u8::try_from(ip).unwrap()], 50000));
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .extension(ConnectInfo(peer));
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status().as_u16();
    let reply = to_bytes(response.into_body(), 128 * 1024).await.unwrap();
    (status, serde_json::from_slice(&reply).unwrap())
}

#[test]
fn tenant_environment_formats_and_bindings() {
    let url = "auth0://client@tenant.castvane.test?aud=https%3A%2F%2Fcore.castvane.test%2F&user=auth0%7Cbootstrap";
    let encoded = general_purpose::STANDARD.encode(br#"{"domain":"tenant.castvane.test","audience":"https://core.castvane.test/","clientid":"client","users":["auth0|bootstrap"]}"#);
    for input in [url, encoded.as_str()] {
        let settings = Settings {
            enable: true,
            tenants: Some(parse_environment(input).unwrap()),
        };
        assert!(settings.validate("admin"));
        assert_eq!(
            settings.bindings("admin").next().unwrap().subject,
            "auth0|bootstrap"
        );
        assert_eq!(
            settings.discovery().next().unwrap(),
            format!("auth0 domain={DOMAIN} audience={AUDIENCE} clientid=client")
        );
    }
    assert!(parse_environment("auth0://client@tenant.castvane.test:8443?aud=x").is_err());
    let invalid: Settings = serde_json::from_value(json!({"enable":true,"tenants":[
        {"domain":"127.0.0.1", "audience":"x", "clientid":"client","users":["auth0|bootstrap"]}
    ]}))
    .unwrap();
    assert!(!invalid.validate("admin"));
}

#[tokio::test]
async fn auth0_exchange_and_revocation_through_https_jwks() {
    let dir = tempfile::tempdir().unwrap();
    let cert = dir.path().join("issuer.crt");
    let tls_key = dir.path().join("issuer.key");
    let rsa_key = dir.path().join("jwt.key");
    openssl(
        &[
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:P-256",
            "-noenc",
            "-days",
            "1",
            "-subj",
            "/CN=tenant.castvane.test",
            "-addext",
            "subjectAltName=DNS:tenant.castvane.test",
            "-addext",
            "basicConstraints=critical,CA:FALSE",
            "-keyout",
            tls_key.to_str().unwrap(),
            "-out",
        ],
        &cert,
    );
    openssl(&["genpkey", "-algorithm", "RSA", "-out"], &rsa_key);
    let modulus = openssl(&["rsa", "-noout", "-modulus", "-in"], &rsa_key);
    let modulus = std::str::from_utf8(&modulus)
        .unwrap()
        .trim()
        .strip_prefix("Modulus=")
        .unwrap();
    let bytes: Vec<_> = (0..modulus.len())
        .step_by(2)
        .map(|offset| u8::from_str_radix(&modulus[offset..offset + 2], 16).unwrap())
        .collect();
    let jwks = json!({"keys":[{
        "kty":"RSA", "alg":"RS256","use":"sig","kid":"fixture-signing-key",
        "e":"AQAB","n":general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    }]});
    let key = EncodingKey::from_rsa_der(&openssl(
        &["rsa", "-traditional", "-outform", "DER", "-in"],
        &rsa_key,
    ));
    let listener = TlsListener::bind(
        &json!({"enable":true,"address":"127.0.0.1:0","cert_file":cert,"key_file":tls_key}),
        None,
        Certificates::new(),
        None,
    )
    .await
    .unwrap()
    .unwrap();
    let address = listener.local_addr().unwrap().0;
    let keys = Arc::new(tokio::sync::RwLock::new(jwks));
    let served_keys = keys.clone();
    let fetched = Arc::new(AtomicUsize::new(0));
    let calls = fetched.clone();
    let issuer = Router::new().route(
        "/.well-known/jwks.json",
        get(move || async move {
            calls.fetch_add(1, Ordering::Relaxed);
            Json(served_keys.read().await.clone())
        }),
    );
    let issuer = tokio::spawn(async move { axum::serve(listener, issuer).await.unwrap() });

    let database = dir.path().join("core.sqlite");
    let media = dir.path().join("media");
    let environment = Environment::from_lookup(|name| match name {
        "CORE_DATABASE_PATH" => database.to_str().map(str::to_owned),
        "CORE_STORAGE_DISK_DIR" => media.to_str().map(str::to_owned),
        "CORE_API_AUTH_PASSWORD" => Some(PASSWORD.into()),
        _ => None,
    })
    .unwrap();
    let mut app = App::open(environment).await.unwrap();
    app.auth0.client = reqwest::Client::builder()
        .https_only(true)
        .no_proxy()
        .resolve(DOMAIN, address)
        .tls_certs_only([reqwest::Certificate::from_pem(&std::fs::read(cert).unwrap()).unwrap()])
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap();
    let app = Arc::new(app);
    let router = router(app.clone());
    let (code, local) = request(
        &router,
        "POST",
        "/api/login",
        json!({"username":"admin","password":PASSWORD}),
        None,
    )
    .await;
    assert_eq!(code, 200);
    let local = local["access_token"].as_str().unwrap();
    assert_eq!(
        request(
            &router,
            "POST",
            "/api/v3/iam/user",
            json!({"name":"scoped","auth":{"api":{"userpass":PASSWORD}}}),
            Some(local)
        )
        .await
        .0,
        200
    );
    assert_eq!(
        request(
            &router,
            "PUT",
            "/api/v3/config",
            json!({"version":3,"api":{"auth":{"auth0":{
                "enable":true,"tenants":[{"domain":DOMAIN,"audience":AUDIENCE,"clientid":"client",
                    "users":["auth0|bootstrap"],"bindings":{"auth0|managed":"scoped"}}]
            }}}}),
            Some(local)
        )
        .await
        .0,
        200
    );
    let (_, discovery) = request(&router, "GET", "/api", Value::Null, None).await;
    assert_eq!(
        discovery["auths"][1],
        format!("auth0 domain={DOMAIN} audience={AUDIENCE} clientid=client")
    );
    assert!(discovery.get("id").is_none());

    assert_eq!(
        request(
            &router,
            "POST",
            "/api/login",
            json!({"username":"admin","password":PASSWORD}),
            Some("expired-bearer"),
        )
        .await
        .0,
        200
    );
    let now = crate::engine::unix_now();
    let claims = json!({"iss":ISSUER,"sub":"auth0|bootstrap","aud":[AUDIENCE,"https://userinfo.castvane.test/"],
        "azp":"client","iat":now,"exp":now+90});
    let sign_with = |claims: &Value, kid: &str| {
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some(kid.into());
        encode(&header, claims, &key).unwrap()
    };
    let sign = |claims: &Value| sign_with(claims, "fixture-signing-key");
    for (field, invalid) in [
        ("iss", json!("https://another.castvane.test/")),
        ("aud", json!("https://wrong.castvane.test/")),
        ("azp", json!("different-client")),
        ("sub", json!("auth0|unknown")),
        ("exp", json!(now - 1)),
        ("nbf", json!(now + 1000)),
    ] {
        let mut input = claims.clone();
        input[field] = invalid;
        assert_eq!(
            request(
                &router,
                "POST",
                "/api/login",
                json!({}),
                Some(&sign(&input))
            )
            .await
            .0,
            403,
            "{field}"
        );
    }
    let original = sign(&claims);
    let invalid_signature = format!("{}.AQ", original.rsplit_once('.').unwrap().0);
    assert_eq!(
        request(
            &router,
            "POST",
            "/api/login",
            json!({}),
            Some(&invalid_signature)
        )
        .await
        .0,
        403
    );
    assert_eq!(
        request(
            &router,
            "GET",
            "/api/v3/config",
            Value::Null,
            Some(&original)
        )
        .await
        .0,
        401
    );
    let (status, exchange) =
        request(&router, "POST", "/api/login", json!({}), Some(&original)).await;
    assert_eq!(status, 200, "{exchange}");
    let access = exchange["access_token"].as_str().unwrap();
    let refresh = exchange["refresh_token"].as_str().unwrap();
    assert_eq!(
        request(&router, "GET", "/api/v3/config", Value::Null, Some(access))
            .await
            .0,
        200
    );
    let (status, renewed) = request(
        &router,
        "GET",
        "/api/login/refresh",
        Value::Null,
        Some(refresh),
    )
    .await;
    assert_eq!(status, 200);
    for token in [access, refresh, renewed["access_token"].as_str().unwrap()] {
        let local = jsonwebtoken::dangerous::insecure_decode::<Value>(token)
            .unwrap()
            .claims;
        assert_eq!(local["exp"], now + 90);
        assert!(local["generation"].as_str().unwrap().starts_with("auth0:"));
        assert!(!local.to_string().contains("auth0|bootstrap"));
    }

    let mut scoped = claims.clone();
    scoped["sub"] = json!("auth0|managed");
    let (status, scoped_tokens) = request(
        &router,
        "POST",
        "/api/login",
        json!({}),
        Some(&sign(&scoped)),
    )
    .await;
    assert_eq!(status, 200);
    let scoped_token = scoped_tokens["access_token"].as_str().unwrap();
    assert_eq!(
        request(
            &router,
            "GET",
            "/api/v3/config",
            Value::Null,
            Some(scoped_token)
        )
        .await
        .0,
        403
    );
    assert_eq!(
        request(
            &router,
            "PUT",
            "/api/v3/iam/user/scoped/revoke",
            json!({}),
            Some(local)
        )
        .await
        .0,
        200
    );
    assert_eq!(
        request(&router, "GET", "/api", Value::Null, Some(scoped_token))
            .await
            .0,
        401
    );
    assert_eq!(fetched.load(Ordering::Relaxed), 1);
    let entry = app.auth0.issuers.lock().await.get(ISSUER).unwrap().clone();
    entry.lock().await.attempted = Some(Instant::now());
    keys.write().await["keys"][0]["kid"] = json!("next-key");
    let rotated = sign_with(&claims, "next-key");
    let (status, _) = request(&router, "POST", "/api/login", json!({}), Some(&rotated)).await;
    assert_eq!(status, 403);
    assert_eq!(fetched.load(Ordering::Relaxed), 1);
    entry.lock().await.attempted = None;
    let (status, _) = request(&router, "POST", "/api/login", json!({}), Some(&rotated)).await;
    assert_eq!(status, 200);
    assert_eq!(fetched.load(Ordering::Relaxed), 2);
    let (status, _) = request(&router, "POST", "/api/login", json!({}), Some(&original)).await;
    assert_eq!(status, 403);

    assert_eq!(
        request(
            &router,
            "PUT",
            "/api/v3/config",
            json!({"version":3,"api":{"auth":{"auth0":{"enable":false}}}}),
            Some(local)
        )
        .await
        .0,
        200
    );
    assert_eq!(
        request(
            &router,
            "GET",
            "/api/login/refresh",
            Value::Null,
            Some(refresh)
        )
        .await
        .0,
        401
    );
    assert_eq!(
        request(&router, "GET", "/api/v3/config", Value::Null, Some(local))
            .await
            .0,
        200
    );
    app.close().await;
    issuer.abort();
}
