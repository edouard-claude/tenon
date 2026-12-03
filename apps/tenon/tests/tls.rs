use std::{
    fs,
    io::{BufRead, BufReader},
    net::TcpListener,
    process::{Child, Command, Stdio},
};

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
#[test]
fn self_hosted_requires_tls_secrets_and_binds_browser_credentials_to_https() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let cert = dir.path().join("cert.pem");
    let key = dir.path().join("key.pem");
    let openssl = dir.path().join("openssl.cnf");
    fs::write(&openssl,"[req]\nprompt=no\ndistinguished_name=dn\nx509_extensions=ext\n[dn]\nCN=tenon.test\n[ext]\nsubjectAltName=DNS:tenon.test\nbasicConstraints=critical,CA:TRUE\nkeyUsage=critical,digitalSignature,keyCertSign,keyEncipherment\n").unwrap();
    let result = Command::new("openssl")
        .args([
            "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1", "-config",
        ])
        .arg(&openssl)
        .arg("-keyout")
        .arg(&key)
        .arg("-out")
        .arg(&cert)
        .output()
        .unwrap();
    assert!(result.status.success(), "openssl failed");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let origin = format!("https://tenon.test:{port}");
    let config = dir.path().join("config.toml");
    let toml=include_str!("../../../specification/examples/tenon.toml").replace("mode = \"local\"",&format!("mode=\"self_hosted\"\npublic_origin=\"{origin}\"\ntls_cert=\"cert.pem\"\ntls_key_ref=\"test_tls\"")).replace("127.0.0.1:7337",&format!("127.0.0.1:{port}"));
    fs::write(&config, toml).unwrap();
    let cli = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tenon"));
        cmd.arg("--home")
            .arg(&home)
            .arg("--config")
            .arg(&config)
            .env_remove("TENON_API_TOKEN");
        cmd
    };
    assert!(cli().arg("init").output().unwrap().status.success());
    assert_eq!(
        cli()
            .env_remove("TENON_SECRET_TEST_TLS")
            .arg("serve")
            .output()
            .unwrap()
            .status
            .code(),
        Some(3)
    );
    let mut server = Server(
        cli()
            .env("TENON_SECRET_TEST_TLS", fs::read_to_string(&key).unwrap())
            .arg("serve")
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    BufReader::new(server.0.stderr.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), format!("Listening on {origin}"));
    let curl = |path: &str, args: &[&str]| {
        let result = Command::new("curl")
            .args([
                "--noproxy",
                "*",
                "--silent",
                "--show-error",
                "--max-time",
                "4",
                "-i",
                "--cacert",
            ])
            .arg(&cert)
            .args(["--resolve", &format!("tenon.test:{port}:127.0.0.1")])
            .args(args)
            .arg(format!("{origin}{path}"))
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    };
    let get = curl("/login", &[]);
    assert!(
        get.contains("200 OK") && get.contains("__Host-tenon_login_") && get.contains("; Secure")
    );
    let nonce = get
        .split_once("name=\"csrf\" value=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    let cookie = get
        .lines()
        .find_map(|l| {
            l.to_ascii_lowercase()
                .starts_with("set-cookie: ")
                .then(|| l.split_once(": ").unwrap().1.split(';').next().unwrap())
        })
        .unwrap();
    let code = cli()
        .args(["login-code", "--origin", &origin])
        .output()
        .unwrap();
    assert!(code.status.success());
    let code = String::from_utf8(code.stdout).unwrap();
    let signed = curl(
        "/login",
        &[
            "-H",
            &format!("Origin: {origin}"),
            "-b",
            cookie,
            "--data-urlencode",
            &format!("csrf={nonce}"),
            "--data-urlencode",
            &format!("token={}", code.trim()),
        ],
    );
    assert!(
        signed.contains("303 See Other")
            && signed.contains("__Host-tenon_session_")
            && signed.contains("; Secure")
    );
    assert!(curl("/login", &["-H", "Host: outside.invalid"]).contains("403 Forbidden"));
}
